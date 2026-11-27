//! Draws on the host GPU (decision 0007, step 3). A list keeps the state
//! the title sets for its draws (pipeline, descriptor heaps, root
//! arguments, vertex and index buffers, targets); each draw then brings the
//! host list up to date: the host pipeline and our root signature, the
//! user data the translated shaders read, the host copies of the buffers
//! and descriptors they read, and the states of the textures involved.
//! State the host keeps across draws (viewports, scissors, blend factor,
//! stencil reference, topology, targets) is set on the host list as the
//! title sets it.

use std::sync::atomic::{AtomicU64, Ordering};

use victory_shader::resource::RootIndexedView;
use victory_shader::{ResourceType, RootType, UsedResource};

use crate::descriptor::View;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::core::Interface;

use crate::host::HostList;
use crate::object::This;
use crate::pipeline::host::HostPipeline;

/// A root argument as the title set it.
#[derive(Debug, Clone, Default)]
enum Root {
    #[default]
    None,
    /// A descriptor table's first descriptor (an address in a heap).
    Table(u64),
    Constants(Vec<u32>),
    /// A root view's GPU address.
    View(u64),
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct VertexView {
    address: u64,
    size: u32,
    stride: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct IndexView {
    address: u64,
    size: u32,
    format: u32,
}

/// Host states of a depth target, and of a texture shaders read.
const DEPTH_WRITE: u32 = 0x10;
const DEPTH_READ: u32 = 0x20;
const SHADER_RESOURCE: u32 = 0x40 | 0x80;

thread_local! {
    /// While a draw is prepared (`State::bind`, then its targets' states):
    /// the depth target the draw only tests (0: none, or one it writes),
    /// and whether a view its shaders read is of that same texture.
    static TESTED_DEPTH: std::cell::Cell<(usize, bool)> =
        const { std::cell::Cell::new((0, false)) };
    /// While a stage's tables are walked (`State::tables`): whether that
    /// stage's shader can store to buffers (`Translated::stores`).
    static STORES: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    /// While `State::early_textures` runs the texture pass: the
    /// milliseconds and the bytes that run may take, in place of the
    /// pass's own per frame, and whether it runs for a bake draw (which
    /// `VICTORY_HEAP_TEX_LEAN`'s frame budget leaves alone; next 452e3af0).
    static PASS_BUDGET: std::cell::Cell<Option<(u64, u64, bool)>> = const { std::cell::Cell::new(None) };
}

/// The milliseconds of every frame the pass that uploads textures picked
/// by index takes before a shader that picks by index has asked for it
/// (`VICTORY_EARLY_TEXTURES_MS`, 12; 0: never, as before), and the
/// milliseconds it may take just before a draw of the title's decoration
/// bake (`VICTORY_BAKE_TEXTURES_MS`, 1500; 0: nothing special).
///
/// The pass ran only from the first world frame on, where it met some
/// 24,000 slots at once and needed 60-80 frames for them. The title bakes
/// its characters' skin and decorations into textures of its own while it
/// loads, 159-1,165 frames before that (runs 156-174), with a pixel shader
/// that picks its sources by index: whatever was not on the card then was
/// baked as nothing, once, for the run. On the console a texture is there
/// when its bytes are.
fn early_budgets() -> (u64, u64) {
    static MS: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    *MS.get_or_init(|| {
        let ms = |name: &str, default: u64| {
            std::env::var(name).ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(default)
        };
        (ms("VICTORY_EARLY_TEXTURES_MS", 12), ms("VICTORY_BAKE_TEXTURES_MS", 1500))
    })
}

/// Whether a draw of the title's bake finds the textures it picks by index
/// as title memory has them at that moment (`VICTORY_BAKE_EXACT=0`: as the
/// pass leaves them, as before). The pass looks at a slot whose memory was
/// written or mapped a frame or two later, by when the rest of it has
/// landed, and at one uploaded whole a few frames later again, for a title
/// that fills memory unnoticed: a bake in between took the bytes from before
/// (another texture's), and what it bakes stays: coloured specks all over
/// the waitress's face for the whole diner scene (run n01), none in other
/// runs. So the pass ahead of a bake takes those slots too, and its uploads
/// wait for title memory that is being remapped (`crate::texture` `BAKING`).
fn bake_exact() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BAKE_EXACT").is_none_or(|v| v != "0"))
}

/// Whether a texture found changed with nothing to tell of it is looked at
/// again in the next frame (`VICTORY_RECHECK_SOON=0`: after four, as
/// before).
fn recheck_soon() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_RECHECK_SOON").is_none_or(|v| v != "0"))
}

/// Frames ahead the pass before a bake takes slots from that are due only
/// then ([`bake_exact`]): those of notices (1 and 2), and the first looks
/// again ([`RECHECK_FRAMES`]), these at the frame's first bake alone (a
/// look reads 48 KiB, and a frame bakes up to sixteen times).
const BAKE_AHEAD: [u64; 2] = [12, 2];

/// What [`crate::descriptor::host::HostHeap::texture_news`] said when the
/// pass before a bake last served all there was, plus one (0: it did not):
/// until something is new, the next bakes of the frame need no pass.
static BAKE_SERVED: AtomicU64 = AtomicU64::new(0);

// From cool_fox f4b48ad76 (codec_d), as carried by ScarlettPort.
/// Free-threaded wrapper around a reusable upload-only [`HostList`] protected
/// by [`BAKE_UPLOAD`]. D3D12 command allocators, lists, and retained COM
/// resources are free-threaded when externally synchronized.
struct BakeList(HostList);
// SAFETY: accessed exclusively under `BAKE_UPLOAD`'s mutex.
unsafe impl Send for BakeList {}

/// Serializes synchronous one-shot ped/decoration bake uploads across
/// concurrent `VICTORY_THIN=1` recording threads and owns the reusable
/// upload-only host command list.
static BAKE_UPLOAD: std::sync::Mutex<Option<BakeList>> = std::sync::Mutex::new(None);

/// Pending descriptor publications for a synchronous bake upload pass: slots
/// stay on `neutral()` (or their previous compatible view) until the dedicated
/// upload list has finished executing on the host GPU.
struct BakeSync {
    publish: Vec<(u32, u64, u64)>,
    keep: Vec<std::sync::Arc<crate::resource::HostTexture>>,
}

/// The pixel shaders of the title's decoration bake (the title:
/// `PS_BakeDecorations_*`), by the first 16 hex digits of their hash as the
/// frame listings print it. They draw into a 256x256 corner of 2048x2048
/// targets and name no texture in a table.
const BAKE_PIXEL_SHADERS: [&str; 4] =
    ["c0a7fe77b1862e10", "0d1575a396dfe513", "b7cfd8dda91ebb6b", "280967ad158cee0b"];

const BAKE_EXTRA_PIXEL_SHADERS: [&str; 3] = ["fa455c8a3c32577b", "d126bcae5d5d8d26", "fcee612943c008e0"];
const BAKE_GEOMETRY_SHADERS: [&str; 2] = ["089d6271be6650ef", "d4111a6e6ea49d91"];

fn bake_shader_known(hash: &str, wide: bool) -> bool {
    BAKE_PIXEL_SHADERS.contains(&hash)
        || (wide && (BAKE_EXTRA_PIXEL_SHADERS.contains(&hash) || BAKE_GEOMETRY_SHADERS.contains(&hash)))
}

fn wide_bake_shape(depth: usize, targets: usize, first: Option<(u64, u32)>) -> bool {
    depth == 0 && targets >= 4 && first.is_some_and(|(w, h)| w >= 512 && w == u64::from(h))
}

/// Whether a bake draw makes the host slots of the textures its data names
/// (`State::bake_sources`): on unless `VICTORY_BAKE_SLOTS=0`.
fn bake_slots_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BAKE_SLOTS").is_none_or(|v| v != "0"))
}

/// The most texture slots one bake draw's data is taken to name (the probe
/// found 12 to 26).
const BAKE_SLOTS_MOST: usize = 256;

/// What `State::bake_sources` found for one bake draw.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct BakeSources {
    named: u64,
    made: u64,
    no_host_slot: u64,
    unmapped: u64,
    empty: u64,
}

/// The view heap slots a draw of the decoration bake picks its textures by:
/// the dwords of the memory its tables and roots name (`buffers`) that are
/// slots `is_texture` says hold a texture view, from 16 on (below are the
/// title's own fixed slots; the rest of small values are mostly counts and
/// flags), sorted, each once, at most `most`. A dword that only looks like
/// a slot is taken too: making its slot ready costs a little, missing a
/// real one bakes nothing.
fn bake_named_slots(buffers: &[(u64, Vec<u8>)], most: usize, mut is_texture: impl FnMut(u32) -> bool) -> Vec<u32> {
    let mut seen = std::collections::BTreeSet::new();
    let mut slots = std::collections::BTreeSet::new();
    for (_, bytes) in buffers {
        for c in bytes.chunks_exact(4) {
            let v = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            if v < 16 || !seen.insert(v) {
                continue;
            }
            if is_texture(v) {
                slots.insert(v);
            }
        }
    }
    slots.into_iter().take(most).collect()
}

/// The title memory of the texture `view` shows: address, bytes, and
/// whether the title fills it (the host neither renders to nor writes it).
fn texture_span(view: &View) -> Option<(u64, u64, bool)> {
    match view {
        View::Placed(false, resource, desc) if resource[0] != 1 => {
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            let bytes = crate::resource::placed_bytes_from(resource, crate::resource::first_mip(desc))?;
            Some((address, bytes, true))
        }
        View::Shader(r, _) => crate::resource::texture_span(*r as This),
        _ => None,
    }
}

/// Which of the start, the middle and the end of `[at, at + len)` (4 KiB
/// each, bits 0, 1 and 2) hold any byte that is not zero; unmapped pages
/// read as zeros.
pub(crate) fn windows_with_data(at: u64, len: u64) -> u8 {
    const W: usize = 4096;
    if len == 0 {
        return 0;
    }
    let len = len as usize;
    let spots = [0usize, (len / 2) & !0xfff, len.saturating_sub(W)];
    let mut bits = 0u8;
    let mut buf = [0u8; W];
    for (i, &from) in spots.iter().enumerate() {
        let n = W.min(len - from);
        buf[..n].fill(0);
        crate::host::copy_mapped(buf.as_mut_ptr(), (at as usize + from) as *const u8, n, false);
        if buf[..n].iter().any(|&b| b != 0) {
            bits |= 1 << i;
        }
    }
    bits
}

/// Since the start: early runs of the texture pass, and those of them
/// made for a bake draw.
pub(crate) static EARLY_TEXTURE_PASSES: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Whether a buffer range a shader names through an unordered access view
/// is given to shaders as written (snapshot before the submission, compare
/// and write back after) only if that shader's code can store to buffers.
/// The title binds buffers its shaders only read through such views, and
/// every range declared costs a snapshot and a compare of its bytes: 3.97
/// GB a frame in 31 submissions, 0.49 s of snapshots and 0.28 s of
/// comparing (run 28). On by default; `VICTORY_WRITE_SKIP=0` declares
/// every such range, as before.
fn write_skip() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WRITE_SKIP").is_none_or(|v| v != "0"))
}

/// A run of indirect records clamped in one pass ([`windows`]): the host
/// copy they came from (its number), their kind and stride, the offset of
/// the first in that copy, how many, and the list's scratch buffer that
/// holds them clamped, record `i` at `i * step`.
#[derive(Clone)]
struct Window {
    copy: u64,
    kind: u32,
    stride: u32,
    /// How far apart the records are in the copy, and in the scratch
    /// buffer: what the title walks them by ([`windows`]).
    step: u32,
    base: u64,
    records: u32,
    scratch: ID3D12Resource,
}

/// The most records clamped in one pass ([`windows`]).
const WINDOW_MOST: u64 = 64;

/// Whether indirect draws that read record after record of one argument
/// buffer are clamped a window at a time (`VICTORY_INDIRECT_WINDOW=1`; off
/// by default).
///
/// The title issues its mesh draws one record per call, each from the next
/// slot of the same argument buffer: 3,460 a frame in gameplay, and before
/// each our clamp ran as a compute dispatch of its own between two waits,
/// so the card went from drawing to compute and back for every record. In
/// the timing run of the lit scene (run 79) a shadow draw of next to
/// nothing cost 14-16 microseconds, 4,126 records a frame.
///
/// With the switch, when a draw asks for a record a short step after the
/// one drawn before, the clamp takes that record and the ones that step
/// apart after it (16, then twice as many each time, [`WINDOW_MOST`] at
/// most, never past the buffer) into
/// the list's scratch buffer in one pass, and the draws that follow read
/// their record there with no pass of ours and no barrier (the scratch
/// buffer stays readable as arguments until the next clamp), until one of
/// these: a compute
/// dispatch, a direct draw, an indirect call with a count buffer or more
/// than one record, a draw whose shaders can store to buffers, a record
/// outside the window, another host list.
///
/// The step is the one the title is seen to take, not the stride its
/// command signature names: it draws one record a call, for which the
/// stride means nothing, and the title names 12 bytes (the three
/// words of a mesh dispatch) for records it keeps 32 bytes apart (2,173 of
/// a frame's 3,349 mesh records in run 87's listed frame; 283 are 16
/// apart, which ends a window). Walked by the named stride the window
/// never opened: run 87, with the switch, still clamped 5,068 records a
/// frame one at a time.
///
/// What it costs the guard against garbage records: nothing against a
/// hang (every record is bounded as before and charged to the list's
/// budget as before), but the budget is charged when a window is clamped,
/// so also for records of the window's tail that are never drawn. Those
/// hold garbage in this title (slots of all ones: run 93 spent lists'
/// budgets on them and emptied the draws after), so in a window a record
/// that asks for more than can run is left empty and charges nothing
/// (`crate::indirect::bound_ahead`); a tail record that looks real is
/// charged what it asks, a few thousand of 2^27. And arguments the title's CPU side changes are seen as
/// before, at the next submission.
fn windows() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_INDIRECT_WINDOW").is_some_and(|v| v == "1"))
}

/// From avatarmanz 631400f, 3e04ca0, 15c3d0e, also Grimkaaah f2586ef4d.
/// In-place indirect arguments/counts must be clamped at their execution,
/// after earlier shader writes, rather than ahead in a batch or window.
/// Independent opt-in here (VICTORY_PORT_CONSTANTS_ORDER=1, default off).
/// Each ordered execution closes both caches, so live flips need no drain
/// beyond the normal submission boundary; existing recordings keep their order.
fn in_place_order() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    victory_core::flip::PORT_CONSTANTS_ORDER.on(*ON.get_or_init(|| {
        std::env::var_os("VICTORY_PORT_CONSTANTS_ORDER").is_some_and(|v| v == "1")
    }))
}

#[cfg(test)]
#[test]
fn in_place_order_reads_the_flip_without_caching_it() {
    use victory_core::flip::{PORT_CONSTANTS_ORDER, Side};
    let _restore = crate::flip::tests::Restore::new(vec![&PORT_CONSTANTS_ORDER]);
    PORT_CONSTANTS_ORDER.set(Side::A);
    assert!(!in_place_order());
    PORT_CONSTANTS_ORDER.set(Side::B);
    assert!(in_place_order());
    PORT_CONSTANTS_ORDER.set(Side::A);
    assert!(!in_place_order());
}

/// Whether indirect executions of one record are clamped in batches
/// (`crate::indirect::batch`; `VICTORY_INDIRECT_BATCH=0`: each on its own,
/// or in windows ([`windows`])).
///
/// A frame of gameplay has 4,809 indirect executions (a capture: 3,523 mesh
/// draws, 948 dispatches, 338 draws), and with the windows still 2,355
/// clamps: each a dispatch between two full waits, with the scratch buffer
/// moved twice. The replayed frame's 84.6 ms are 75.3 ms with the clamps in
/// 133 passes, and 77.7 ms in the 980 of this.
///
/// A batch is opened by the first execution after a point where arguments
/// may have changed, and all executions up to the next such point read
/// theirs from it, each exactly the record it asks for (windows guess which
/// are next, and clamp what they do not know). Arguments in buffers change
/// by dispatches and by draws whose shaders store to buffers; those end the
/// batch, so the record an execution reads is clamped after all that was
/// recorded before it, and the pass waits for all of it, exactly as the
/// clamp of its own did. Between two executions of a batch is no wait of
/// ours: there is nothing between them to wait for but draws that store to
/// no buffer.
///
/// `VICTORY_INDIRECT_BATCH=2`: a dispatch does not end the batch before the
/// title waits for it (a barrier, or a pipeline sync) or draws: what a
/// dispatch writes is not there for a later command without a wait, and
/// dispatches the title runs side by side (its tile classes, up to 92 at a
/// time) are not held up by waits of ours. Off: whether the title has ways
/// to wait that do not pass through its lists' methods is not known.
fn batches() -> u8 {
    static ON: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_INDIRECT_BATCH").as_deref() {
        Ok("0") => 0,
        Ok("2") => 2,
        _ => 1,
    })
}

/// Since the last per-second line: indirect executions run, batch passes
/// opened ([`batches`]), and clamps of their own (a window, a count buffer,
/// or no batch), each of those two a dispatch of ours between two waits in
/// the list that draws. Belobug's `VICTORY_HOIST_CLAMPS` (its ccab9730)
/// moves the clamps of a run of draws to a list before it; here the batch
/// clamps a run in one pass at its first execution, so what is left to
/// move is these passes ([`clamp_line`]).
pub(crate) static CLAMP_PASSES: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// The per-second line of [`CLAMP_PASSES`].
pub(crate) fn clamp_line(frames: f64) {
    let [runs, passes, alone] = CLAMP_PASSES.each_ref().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames);
    tracing::info!(
        "indirect clamps per frame: {runs:.0} indirect executions, {passes:.1} batch passes (VICTORY_INDIRECT_BATCH={}), \
         {alone:.1} clamps of their own (VICTORY_INDIRECT_WINDOW={}): each a dispatch between two waits in the list that draws",
        batches(),
        u8::from(windows())
    );
}

/// The records clamped by the pass opened last ([`batches`]).
struct Batch {
    table: crate::indirect::batch::Table,
    scratch: ID3D12Resource,
    /// Dispatches since, which may have written arguments
    /// (`VICTORY_INDIRECT_BATCH=2`).
    wrote: bool,
}

/// The host copies arguments were read from last: what a batch opens with,
/// as the executions after the first may read theirs from another one.
static ARGUMENT_COPIES: std::sync::Mutex<Vec<std::sync::Weak<crate::shadow::Shadow>>> = std::sync::Mutex::new(Vec::new());

/// [`ARGUMENT_COPIES`] that live, and `first` put in front of them.
fn argument_copies(first: &std::sync::Arc<crate::shadow::Shadow>) -> Vec<(u64, ID3D12Resource)> {
    let mut copies = ARGUMENT_COPIES.lock().unwrap_or_else(|e| e.into_inner());
    let live: Vec<_> = copies.iter().filter_map(std::sync::Weak::upgrade).filter(|s| s.id() != first.id()).collect();
    *copies = std::iter::once(first)
        .chain(&live)
        .take(crate::indirect::batch::SOURCES)
        .map(std::sync::Arc::downgrade)
        .collect();
    live.iter().map(|s| (s.id(), s.buffer.clone())).collect()
}

/// Snapshot ordered view identities, formats/subresources, and view dimensions.
/// Called only by the enabled census when targets are bound, never per draw.
#[cfg(feature = "diagnostics")]
fn census_targets(handles: &[u64], depth: u64) -> crate::draw_census::Targets {
    use crate::draw_census::{Targets, bucket, hash_word};
    let mut result = Targets {
        colours: handles.len().min(255) as u8,
        depth: depth != 0,
        size: 0,
        signature: 0xcbf29ce484222325,
    };
    hash_word(&mut result.signature, handles.len() as u64);
    hash_word(&mut result.signature, u64::from(depth != 0));
    for (handle, is_depth) in handles.iter().copied().map(|h| (h, false)).chain((depth != 0).then_some((depth, true))) {
        let record = if is_depth { crate::descriptor::dsv_record(handle) } else { crate::descriptor::rtv_record(handle) };
        let Some(record) = record else {
            hash_word(&mut result.signature, handle);
            continue;
        };
        let (resource, words) = record.key();
        hash_word(&mut result.signature, resource as u64);
        for word in words { hash_word(&mut result.signature, u64::from(word)); }
        if let Some(texture) = crate::resource::host_made(record.resource) {
            // SAFETY: the view's live host resource.
            let desc = unsafe { texture.GetDesc() };
            // 2D and 2D array RTV/DSV descriptions put MipSlice first in
            // the union. Multisampled views have no mip slice.
            let mip = if words[0] != 0 && if is_depth { matches!(words[2], 3 | 4) } else { matches!(words[2], 4 | 5) } {
                words[3].min(63)
            } else { 0 };
            let width = (desc.Width >> mip).max(1);
            let height = (u64::from(desc.Height) >> mip).max(1);
            hash_word(&mut result.signature, width);
            hash_word(&mut result.signature, height);
            result.size = result.size.max(bucket(width, height));
        }
    }
    result
}

/// What one title list has set, and what its host list was last given.
#[derive(Default)]
pub(crate) struct State {
    pipeline: usize,
    /// View heap, sampler heap.
    heaps: [usize; 2],
    graphics: Vec<Root>,
    compute: Vec<Root>,
    vertex: [VertexView; 32],
    index: IndexView,
    /// Bound render target and depth resources, for their host states.
    targets: Vec<usize>,
    #[cfg(feature = "diagnostics")]
    census_targets: crate::draw_census::Targets,
    #[cfg(feature = "diagnostics")]
    census_no_pipeline: bool,
    depth: usize,
    /// The host state the bound depth view needs ([`depth_state`]).
    depth_state: u32,
    /// The title's primitive topology (the host's may differ).
    topology: u32,
    /// What the title set that goes straight onto the host list, kept for
    /// the host list that continues this one after a cut ([`State::replay`]):
    /// whether a topology was set, the render target and depth handles, the
    /// viewports, the scissors, the blend factor and the stencil reference.
    topology_set: bool,
    target_handles: Vec<u64>,
    depth_handle: u64,
    targets_set: bool,
    /// LOCAL (fxceless a35c557393): the formats of the views
    /// [`State::set_targets`] bound (eight targets, then depth), for the
    /// draws' pipelines (`crate::pipeline::host_pipeline_for`).
    target_formats: crate::pipeline::host::TargetFormats,
    /// The render target views and the depth view the host list has, once
    /// it has any ([`State::set_targets`]): per view the host texture (0:
    /// a null view) and what its descriptor says.
    host_targets: Option<(Vec<TargetKey>, Option<TargetKey>)>,
    viewports: Vec<D3D12_VIEWPORT>,
    scissors: Vec<RECT>,
    blend: Option<[f32; 4]>,
    stencil: Option<u32>,
    depth_bounds: Option<[f32; 2]>,
    /// The indirect records clamped last, if later draws may still read
    /// them ([`windows`]).
    window: Option<Window>,
    /// The records clamped in a batch, if later executions may still read
    /// them ([`batches`]).
    batch: Option<Batch>,
    /// The user data bound last, of the last stage that has some (for the
    /// report of a removed device, `crate::host::indirects`).
    #[cfg(feature = "diagnostics")]
    user: Vec<u32>,
    /// The tables the last bind made afresh for a program the stand-in for
    /// the indirect light follows (`crate::ambient`): root parameter, bytes
    /// into the view heap.
    ambient_tables: Vec<(u8, u32)>,
    /// What the host list has: pipeline, root signature, heaps.
    host_pipeline: usize,
    /// Graphics, compute.
    host_roots: [usize; 2],
    host_heaps: [usize; 2],
    /// Tables made afresh in this list: (table, slot count, contents) → first
    /// dynamic slot.
    fresh_tables: std::collections::HashMap<(u64, u32, u64), FreshTable, std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    /// Title heap address, host heap identity, first slot, and slot count.
    /// Given back when the list has run, is reset or released.
    dynamic: Vec<(usize, u64, u32, u32)>,
    /// Root SRVs bound as one-view tables in this list: (title heap, title
    /// address; 0 for none) → dynamic slot, and the host copy the slot
    /// shows: later draws of the list bring that one up to date, whatever
    /// copy the address would find by then (`shadow.rs` `tails`).
    root_srv_slots: std::collections::HashMap<(usize, u64), RootSlot>,
    /// PORT_CBV roots keep their 64 KiB range and the exact copy first bound.
    raw_cbv_roots: std::collections::HashMap<(usize, u64, bool), RawCbvRoot>,
    /// Root UAVs bound as one-view tables in this list, likewise.
    root_uav_slots: std::collections::HashMap<(usize, u64), RootSlot>,
    /// The list ran and its dynamic slots were given back.
    tables_gone: bool,
    /// Counts while a cut-short dispatch is bound and run.
    /// fxceless/victory-fork #994 (PiloteCode), f90061d6.
    limits: Option<[u32; 3]>,
    /// This recording, for [`crate::descriptor::host::HostHeap::make_listed`]
    /// (0: it has none yet).
    recording: u64,
    /// `VICTORY_DRAW_FAST`: textures the host list made readable.
    seen: Seen,
}

/// Whether a draw passes over textures its tables name that its host list
/// already made readable (`VICTORY_DRAW_FAST=1`; off by default).
///
/// Each full read looks up the host copy, asks for its upload and its state,
/// taking the texture's, list's and staging table's locks. Draw after draw
/// reads the same textures: the upload is recorded once per list, and the
/// read state stands until a transition changes it. A small direct-mapped
/// table remembers the resource and first mip with [`HostList::states_stamp`].
/// The stamp changes when a texture leaves a read state, not when it enters
/// one, so a first upload leaves other readable textures' notes standing.
/// [`crate::resource::COPIES_REPLACED`] also guards each note: a sharper
/// host copy, an idle copy let go, or a released resource invalidates it.
/// Buffers (their refreshes), the tested depth target, aliased textures and
/// textures with colour twins are never passed over.
///
/// Descriptor slots are still made as before. This base's `HostHeap::mirror`
/// already finds made slots without its lock; the reference's DRAW_FAST
/// mirror shortcut is therefore unnecessary here.
/// shortcut: the host copy's last-use moment (`resource::hosted`, for the
/// idle sweep) and diagnostics' texture notes are refreshed on the first
/// read per list/stamp/replacement generation, rather than on every draw.
pub(crate) fn draw_fast() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let env = *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_DRAW_FAST").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                "draws pass over textures their list already made readable (VICTORY_DRAW_FAST=1)"
            );
        }
        on
    });
    victory_core::flip::DRAW_FAST.on(env)
}

/// Textures passed over and looked at in full since the last frame line.
pub(crate) static SEEN: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Direct-mapped notes by resource and first mip. Collisions simply cause
/// another full read; storage is allocated only when a texture is noted.
#[derive(Default)]
struct Seen {
    slots: Vec<(u64, u64, usize, u32)>,
    hits: u64,
    misses: u64,
}

impl Seen {
    const SLOTS: usize = 512;

    fn at((resource, first): (usize, u32)) -> usize {
        let h = (resource as u64 ^ u64::from(first) << 48).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        (h >> (64 - Self::SLOTS.trailing_zeros())) as usize
    }

    /// Whether `key` was made readable under both generations (stamp != 0).
    fn has(&self, stamp: u64, replaced: u64, key: (usize, u32)) -> bool {
        self.slots.get(Self::at(key)) == Some(&(stamp, replaced, key.0, key.1))
    }

    fn add(&mut self, stamp: u64, replaced: u64, key: (usize, u32)) {
        if self.slots.is_empty() {
            self.slots = vec![(0, 0, 0, 0); Self::SLOTS];
        }
        self.slots[Self::at(key)] = (stamp, replaced, key.0, key.1);
    }

    fn count(&mut self) {
        if self.hits + self.misses > 0 {
            SEEN[0].fetch_add(std::mem::take(&mut self.hits), Ordering::Relaxed);
            SEEN[1].fetch_add(std::mem::take(&mut self.misses), Ordering::Relaxed);
        }
    }
}

pub(crate) fn fast_line(frames: f64) {
    let [passed, looked] = SEEN.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
    if passed + looked != 0 {
        let passed = passed as f64 / frames;
        let looked = looked as f64 / frames;
        tracing::info!(
            "draw textures per frame (VICTORY_DRAW_FAST): {passed:.0} passed over, {looked:.0} looked at in full"
        );
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.seen.count();
        for &(heap, id, first, n) in &self.dynamic {
            crate::descriptor::release_dynamic(heap, id, first, n);
        }
    }
}

impl State {
    /// Dynamic slots held by this list, including its references to shared tables.
    pub(crate) fn dynamic_held(&self) -> u64 {
        self.dynamic.iter().map(|&(_, _, _, n)| u64::from(n)).sum()
    }

    /// The list's submission has run (submissions are waited for): the
    /// dynamic slots its tables were made in are given back, not kept
    /// until the title resets the list. A frame of the opening cutscene
    /// asks for 12,500 tables; held until the resets they ran the 131,072
    /// slots out, and up to 4,900 draws a frame went without their tables.
    /// shortcut: a list the title runs a second time without a reset then
    /// reads slots others may have taken (logged once).
    pub(crate) fn tables_done(&mut self) {
        self.seen.count();
        if self.tables_gone && self.dynamic.is_empty() {
            return;
        }
        if self.tables_gone {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!("a list ran again after its descriptor tables were given back"));
        }
        for (heap, id, first, n) in self.dynamic.drain(..) {
            crate::descriptor::release_dynamic(heap, id, first, n);
        }
        self.fresh_tables.clear();
        self.recording = 0;
        self.root_srv_slots.clear();
        self.raw_cbv_roots.clear();
        self.root_uav_slots.clear();
        self.tables_gone = true;
    }
}

/// An experiment on the title's scissor rectangles (`VICTORY_SCISSOR_TEST=full`):
/// they are all widened to the whole target. The title's room at
/// the start of the prologue lost its walls in five runs of seven, and in
/// those runs the player's body and the world outside were cut by one
/// rectangle around the window (run 85, frame 2046): one run with this on
/// says whether the walls are drawn and cut away by such a rectangle, or
/// not drawn at all. Off by default: a rectangle the title sets is part of
/// its picture.
fn scissor_test() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_SCISSOR_TEST").as_deref() == Ok("full"))
}

/// An experiment on mesh draws (`VICTORY_MESH_TEST`): 1 for `skip` (none
/// is issued), 2 for `scissor` (each runs its shaders but rasterises one
/// pixel), 0 otherwise. It tells a card hung by a mesh shader from one hung
/// by what the shader's triangles cover.
fn mesh_test() -> u8 {
    static ON: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_MESH_TEST").as_deref() {
        Ok("skip") => 1,
        Ok("scissor") => 2,
        _ => 0,
    })
}

/// `VICTORY_MESH_TEST=keep:<hex digits>[:<hex digits>]`: only the mesh
/// draws whose mesh shader's hash ends in one of the first digits (and
/// whose digit before it is one of the second, if given) are issued: a
/// search for the shaders that stop the card.
fn mesh_kept(pipeline: usize) -> bool {
    static KEEP: std::sync::OnceLock<Option<(String, String)>> = std::sync::OnceLock::new();
    let Some((last, before)) = KEEP.get_or_init(|| {
        let value = std::env::var("VICTORY_MESH_TEST").ok()?;
        let mut parts = value.strip_prefix("keep:")?.split(':');
        Some((parts.next()?.to_owned(), parts.next().unwrap_or("").to_owned()))
    }) else {
        return true;
    };
    let Some(p) = crate::pipeline::host_pipeline(pipeline as This) else {
        return true;
    };
    let Some(at) = p.name.find("mesh ") else {
        return true;
    };
    let hash = p.name[at + 5..].as_bytes();
    if hash.len() < 16 {
        return true;
    }
    last.as_bytes().contains(&hash[15]) && (before.is_empty() || before.as_bytes().contains(&hash[14]))
}

/// Draws recorded on the host GPU since the last frame line.
static DRAWN: AtomicU64 = AtomicU64::new(0);

/// Draws run on the host so far.
pub(crate) fn drawn() -> u64 {
    DRAWN.load(Ordering::Relaxed)
}

/// The draws traced since the last present (diagnostics builds, with
/// debug logging for this module): logged when the frame comes out black.
#[cfg(feature = "diagnostics")]
static FRAME: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The draws traced since the last call.
#[cfg(feature = "diagnostics")]
pub(crate) fn take_frame() -> Vec<String> {
    std::mem::take(&mut *FRAME.lock().unwrap_or_else(|e| e.into_inner()))
}

/// The cumulative dropped draws, also read by the numbers panel.
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn dropped_now() -> u64 {
    DROPPED.load(Ordering::Relaxed)
}

/// Draws, mesh dispatches and dispatches recorded but not run on the host
/// (no host pipeline) since startup. Readers keep independent baselines.
pub(crate) fn dropped() -> u64 {
    DROPPED.load(Ordering::Relaxed)
}
/// A root SRV's dynamic slot in a list, and the host copy it shows.
type RootSlot = (u32, Option<std::sync::Arc<crate::shadow::Shadow>>);

/// Buffer views of the heap whose slot showed another host buffer than
/// the copy the pass brought up to date for them, since the start
/// (diagnostics; for the memory line). It stays 0 while the pass and the
/// slots agree; with `VICTORY_VIEW_EXTENT=0` it counts the views that were
/// read stale.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_VIEWS_ELSEWHERE: AtomicU64 = AtomicU64::new(0);
/// Passes over the view heap's buffer views for shaders that pick them by
/// index ([`State::heap_buffers`]), and the microseconds they took.
pub(crate) static HEAP_BUFFER_PASSES: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_BUFFER_MICROS: AtomicU64 = AtomicU64::new(0);
/// Of the passes, nanoseconds since the last frame line: looking at slots,
/// the spans and refreshes of their copies, the texture side.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_SPLIT: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Passes after which every buffer slot of the heap was looked at again.
const HEAP_ROUND: u64 = 16;

/// Whether the slots looked at again for no write are a part of them at
/// every pass, each slot at every sixteenth (`VICTORY_HEAP_SPREAD=0`: all of
/// them at every sixteenth pass, as before).
///
/// All at once was some 115 ms on a thread that records the frame, every
/// sixteenth frame (72,000 slots; run record-1: 11 ms a pass in the lines
/// without such a pass, 22 in those of ten frames with one). A slot is
/// looked at as often as before.
fn heap_spread() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HEAP_SPREAD").is_none_or(|v| v != "0"))
}

/// The host copy and range the buffer view of each of a heap's slots reads
/// ([`State::heap_buffers`]), by slot.
#[derive(Default)]
struct HeapRanges<T>(Vec<Option<(T, u64, u64)>>);

impl<T> HeapRanges<T> {
    fn set(&mut self, slot: u32, range: Option<(T, u64, u64)>) {
        let slot = slot as usize;
        if range.is_none() && slot >= self.0.len() {
            return;
        }
        if slot >= self.0.len() {
            self.0.resize_with(slot + 1, || None);
        }
        self.0[slot] = range;
    }

    /// Forgets the slots of one of `parts` parts
    /// (`HostHeap::buffer_slots_of`).
    fn forget_part(&mut self, part: u32, parts: u32) {
        self.0.iter_mut().skip(part as usize).step_by(parts as usize).for_each(|r| *r = None);
    }

    fn ranges(&self) -> impl Iterator<Item = &(T, u64, u64)> {
        self.0.iter().flatten()
    }
}

#[cfg(test)]
mod heap_range_tests {
    use super::{HEAP_ROUND, HeapRanges};

    /// Round by round every slot is looked at again once, whatever was
    /// written between, and what a slot holds is what was found last.
    #[test]
    fn every_slot_is_looked_at_again_in_a_round() {
        const SLOTS: u32 = 1000;
        let mut ranges = HeapRanges(Vec::new());
        ranges.set(7, None);
        assert_eq!(ranges.ranges().count(), 0);
        for slot in (0..SLOTS).step_by(3) {
            ranges.set(slot, Some(((), 0, 1)));
        }
        let parts = HEAP_ROUND as u32;
        for pass in 1..=HEAP_ROUND {
            let part = (pass % HEAP_ROUND) as u32;
            ranges.forget_part(part, parts);
            for slot in (0..SLOTS).step_by(3).filter(|slot| slot % parts == part) {
                assert!(ranges.0[slot as usize].is_none(), "slot {slot} not forgotten");
                ranges.set(slot, Some(((), pass, pass)));
            }
            assert_eq!(ranges.ranges().count(), SLOTS.div_ceil(3) as usize);
        }
        assert!(ranges.ranges().all(|r| r.1 != 0), "a slot not looked at in a round");
        ranges.set(3, None);
        assert_eq!(ranges.ranges().count(), SLOTS.div_ceil(3) as usize - 1);
    }

    /// The spans of 4,400 copies from the ranges of 72,000 slots, as a pass
    /// makes them, by slot and from the table they were in. Run with
    /// `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn spans_of_a_pass() {
        use std::collections::HashMap;
        use std::sync::Arc;
        let copies: Vec<Arc<u64>> = (0..4400).map(Arc::new).collect();
        let (mut table, mut slots) = (HashMap::new(), HeapRanges(Vec::new()));
        for slot in 0..72_000u32 {
            let copy = &copies[slot as usize * 7919 % 4400];
            table.insert(slot, (copy.clone(), u64::from(slot), u64::from(slot) + 64));
            slots.set(slot, Some((copy.clone(), u64::from(slot), u64::from(slot) + 64)));
        }
        fn join<S: std::hash::BuildHasher + Default>(ranges: &mut dyn Iterator<Item = &(Arc<u64>, u64, u64)>) -> usize {
            let mut spans: HashMap<usize, (Arc<u64>, u64, u64), S> = HashMap::default();
            for (copy, from, to) in ranges {
                let span = spans.entry(Arc::as_ptr(copy) as usize).or_insert_with(|| (copy.clone(), *from, *to));
                span.1 = span.1.min(*from);
                span.2 = span.2.max(*to);
            }
            spans.len()
        }
        let best = |f: &mut dyn FnMut() -> usize| {
            (0..30)
                .map(|_| {
                    let t = std::time::Instant::now();
                    assert_eq!(f(), 4400);
                    t.elapsed().as_secs_f64() * 1e3
                })
                .fold(f64::MAX, f64::min)
        };
        println!(
            "{:.2} ms from the table, {:.2} ms by slot",
            best(&mut || join::<std::hash::RandomState>(&mut table.values())),
            best(&mut || join::<std::hash::BuildHasherDefault<crate::host::AddressHash>>(&mut slots.ranges())),
        );
    }
}

/// Textures brought up to date for shaders that pick them by index
/// ([`State::heap_textures`]), the bytes of their memory, and the slots
/// still waiting.
pub(crate) static HEAP_TEXTURES: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_TEXTURE_BYTES: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_TEXTURES_WAITING: AtomicU64 = AtomicU64::new(0);
/// Passes that made no texture because the card had no room
/// (`crate::resource::room`), for the memory line.
pub(crate) static HEAP_TEXTURES_FULL: AtomicU64 = AtomicU64::new(0);
/// Since the start, for the memory line: slots not made because the card
/// had no room, and slots made while it had none, without their largest
/// mips (`crate::resource::ShortOfRoom`).
pub(crate) static HEAP_TEXTURES_REFUSED: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_TEXTURES_SHORT: AtomicU64 = AtomicU64::new(0);

/// Frames after a whole upload of a texture picked by index at which its
/// memory is looked at again, each counted from the look before.
const RECHECK_FRAMES: [u64; 5] = [4, 12, 40, 120, 400];

/// Looks at uploaded textures picked by index that found the memory as it
/// was, and that found it changed (uploaded again), since the start.
pub(crate) static HEAP_TEXTURES_RECHECKED: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Uploads of textures already on the card made while it had no room for
/// new ones, since the start.
pub(crate) static HEAP_TEXTURES_REUPLOADED_FULL: AtomicU64 = AtomicU64::new(0);

/// Whether a pass over the textures picked by index on a full card holds
/// back the slots that need a new host copy (`VICTORY_FULL_CARD_PASS=0`:
/// no, as before: they stay due, each pass looks at the same ones again
/// and stops at the 257th). Held back, such a slot is looked at again
/// after about four seconds or as soon as the card has room, and the pass
/// goes on to the slots behind it: the ones whose host copy exists and
/// only wants bringing up to date, and the ones whose memory went (letting
/// their host copies go is what makes room). What is uploaded while the
/// card has room is the same either way.
fn full_card_pass() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_FULL_CARD_PASS").is_none_or(|v| v != "0"))
}

/// Whether a texture that has its host copy is still brought up to date
/// while the card has no room for new ones (`VICTORY_REUPLOAD_WHEN_FULL=0`:
/// no).
fn reupload_when_full() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_REUPLOAD_WHEN_FULL").is_none_or(|v| v != "0"))
}

/// Whether textures picked by index are looked at again after their upload
/// (`VICTORY_HEAP_RECHECK=0`: no).
fn heap_recheck() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HEAP_RECHECK").is_none_or(|v| v != "0"))
}

#[cfg(test)]
thread_local! {
    static HEAP_TEX_LEAN_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// `VICTORY_HEAP_TEX_LEAN=1` (flippable; ported from next 452e3af0): the
/// pass over textures picked by index ([`State::heap_textures`]) keeps its
/// upload loop within one time budget a frame across its callers
/// (`VICTORY_HEAP_TEX_MS`, catching up `VICTORY_HEAP_TEX_CATCHUP_MS`; bake
/// runs keep theirs), looks at uploaded textures by write-watch or guard
/// instead of reading their memory ([`heap_tex_ask`], [`heap_tex_differs`]),
/// and builds its due list and census in one walk of the queue without
/// sorting all of it.
pub(crate) fn heap_tex_lean() -> bool {
    #[cfg(test)]
    if let Some(on) = HEAP_TEX_LEAN_TEST.with(|value| value.get()) {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    victory_core::flip::HEAP_TEX_LEAN.on(*ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_HEAP_TEX_LEAN").is_some_and(|v| v == "1");
        if on {
            let (ms, catching_up) = heap_tex_ms();
            tracing::info!("VICTORY_HEAP_TEX_LEAN: textures picked by index upload within {ms} ms a frame ({catching_up} ms catching up), looked at again by write-watch, due list without a full sort");
        }
        on
    }))
}

#[cfg(test)]
pub(crate) fn with_heap_tex_lean<T>(on: bool, work: impl FnOnce() -> T) -> T {
    struct Restore(Option<bool>);
    impl Drop for Restore {
        fn drop(&mut self) {
            HEAP_TEX_LEAN_TEST.with(|value| value.set(self.0));
        }
    }
    let _restore = Restore(HEAP_TEX_LEAN_TEST.with(|value| value.replace(Some(on))));
    work()
}

/// With [`heap_tex_lean`]: the milliseconds a frame the upload loop of the
/// pass over textures picked by index may take on the recording threads,
/// all callers but bake runs together, as usual and while a backlog is
/// caught up (`VICTORY_HEAP_TEX_MS`, default 12; `VICTORY_HEAP_TEX_CATCHUP_MS`,
/// default 40). Without it a pass takes up to `VICTORY_TEXTURE_STAGE_MS`
/// (250 ms; three times that catching up) each call.
fn heap_tex_ms() -> (u64, u64) {
    static MS: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    *MS.get_or_init(|| {
        let ms = |name: &str, default: u64| {
            std::env::var(name).ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(default)
        };
        (ms("VICTORY_HEAP_TEX_MS", 12), ms("VICTORY_HEAP_TEX_CATCHUP_MS", 40))
    })
}

/// The time budget left this frame for [`State::heap_textures`]'s upload
/// loop under [`heap_tex_lean`]: `spent` holds the frame and the
/// microseconds spent in it (one word: frame in the high 40 bits).
fn heap_tex_left(spent: &AtomicU64, frame: u64, budget_ms: u64) -> std::time::Duration {
    let word = spent.load(Ordering::Relaxed);
    let used = if word >> 24 == frame & ((1 << 40) - 1) { word & ((1 << 24) - 1) } else { 0 };
    std::time::Duration::from_micros((budget_ms * 1000).saturating_sub(used))
}

/// Adds `us` to this frame's spending (see [`heap_tex_left`]).
fn heap_tex_spend(spent: &AtomicU64, frame: u64, us: u64) {
    let frame = frame & ((1 << 40) - 1);
    let _ = spent.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |word| {
        let used = if word >> 24 == frame { word & ((1 << 24) - 1) } else { 0 };
        Some(frame << 24 | (used + us).min((1 << 24) - 1))
    });
}

/// For the once-a-second line ([`heap_tex_line`], which takes them): calls
/// of [`State::heap_textures`] and their microseconds; looks at textures
/// uploaded whole, of them by write-watch or guard, their microseconds, and
/// those that found a change; uploads noted for such looks by an asking and
/// by a fingerprint, and the microseconds of those notes; calls the frame
/// budget of [`heap_tex_lean`] stopped.
pub(crate) static HEAP_TEX: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
const TEX_CALLS: usize = 0;
const TEX_US: usize = 1;
const TEX_LOOKS: usize = 2;
const TEX_WATCH_LOOKS: usize = 3;
const TEX_LOOK_US: usize = 4;
const TEX_CHANGED: usize = 5;
const TEX_NOTED_ASKED: usize = 6;
const TEX_NOTED_PRINT: usize = 7;
const TEX_NOTE_US: usize = 8;
const TEX_CUT: usize = 9;

/// The asking a later look at a texture picked by index compares with
/// (`VICTORY_HEAP_TEX_LEAN`), made before the pass reads the texture's
/// memory `[at, at + len)` for its upload (a write after it has a higher
/// number; asked after the read, as next 452e3af0 did, a write between
/// the read and the asking would count as the upload's). 0: none, the look
/// takes the fingerprint, as before:
/// - memory neither write-watched nor view memory the guards can hold
///   (`crate::watch::writes` says `None`);
/// - `VICTORY_PAGE_WRITES=0`: DirectStorage's writes into physical pages
///   neither open the guards there nor make the slots due, and only the
///   fingerprint sees them;
/// - pages the title shows at other addresses too: a write through
///   another view is seen by the guards only where they could guard that
///   view as well (`crate::watch` `cover`), and the texture refreshes keep
///   a hash for what they miss there (`crate::texture` "blind").
///
/// Every other way texture bytes change still tells: the title's writes
/// fault or are write-watched; the kernel's reads (`watch::writing`,
/// `watch::kernel_writing`), shaders' writes put into title memory
/// (`watch::landing`, `watch::landed_beside`) and mappings
/// (`descriptor::host::remapped`) open the guards and make the slots due
/// anew; DirectStorage's writes open them (`watch::title_memory_written`).
pub(crate) fn heap_tex_ask(at: u64, len: u64) -> u64 {
    if len == 0 || crate::watch::page_writes() & 3 == 0 {
        return 0;
    }
    let (start, end) = (at as usize, at.saturating_add(len) as usize);
    if !crate::inplace::shown_elsewhere(start & !0xffff, end).is_empty() {
        return 0;
    }
    crate::watch::writes(start, end, true).map_or(0, |(now, _)| now)
}

/// A look at a texture picked by index that was uploaded whole: whether its
/// memory changed since the upload. By its fingerprint; or, asked at the
/// upload ([`heap_tex_ask`], `VICTORY_HEAP_TEX_LEAN`), by any write since
/// that write-watch or the guards found, with no read of the memory. Memory
/// that can no longer be asked is taken as changed: its upload asks again,
/// or takes a fingerprint. Ported from next 452e3af0.
pub(crate) fn heap_tex_differs(look: &crate::descriptor::host::Relook) -> bool {
    if look.asked == 0 {
        return crate::texture::fingerprint(look.at.0, look.at.1) != look.print;
    }
    HEAP_TEX[TEX_WATCH_LOOKS].fetch_add(1, Ordering::Relaxed);
    let (at, len) = (look.at.0 as usize, look.at.1 as usize);
    crate::watch::writes(at, at + len, true).is_none_or(|(_, written)| written.iter().any(|&(_, w)| w > look.asked))
}

/// What the upload of a texture picked by index whole notes for its later
/// looks at memory `at` (address, bytes): the asking made before the read,
/// `pre` (address, bytes, asking), if it covers `at`; else a fingerprint.
fn heap_tex_note(at: (u64, u64), pre: Option<(u64, u64, u64)>, looks: u8, uploaded: u64) -> crate::descriptor::host::Relook {
    let noting = std::time::Instant::now();
    let asked = pre
        .filter(|&(from, bytes, asked)| asked != 0 && from <= at.0 && at.0.saturating_add(at.1) <= from.saturating_add(bytes))
        .map_or(0, |(_, _, asked)| asked);
    let print = if asked == 0 { crate::texture::fingerprint(at.0, at.1) } else { 0 };
    HEAP_TEX[if asked == 0 { TEX_NOTED_PRINT } else { TEX_NOTED_ASKED }].fetch_add(1, Ordering::Relaxed);
    HEAP_TEX[TEX_NOTE_US].fetch_add(noting.elapsed().as_micros() as u64, Ordering::Relaxed);
    crate::descriptor::host::Relook { at, print, looks, uploaded, asked }
}

/// The once-a-second line of the pass over textures picked by index: its
/// calls and time, and the looks at uploaded textures (how many, by what,
/// their time, what they found), per frame.
pub(crate) fn heap_tex_line(frames: f64) {
    let n: [f64; 10] = std::array::from_fn(|i| HEAP_TEX[i].swap(0, Ordering::Relaxed) as f64 / frames);
    if n[TEX_CALLS] == 0.0 {
        return;
    }
    let notes = n[TEX_NOTED_ASKED] + n[TEX_NOTED_PRINT];
    tracing::info!(
        "textures picked by index per frame (VICTORY_HEAP_TEX_LEAN={}): {:.1} calls {:.2} ms; looks at uploaded ones {:.1}          ({:.1} by write-watch or guard, the rest by fingerprint) {:.3} ms ({:.1} us a look), {:.2} found changed;          uploads noted for looks {:.1} ({:.1} by asking, {:.1} by fingerprint) {:.3} ms; {:.2} calls stopped by the frame budget",
        if heap_tex_lean() { "on" } else { "off" },
        n[TEX_CALLS],
        n[TEX_US] / 1e3,
        n[TEX_LOOKS],
        n[TEX_WATCH_LOOKS],
        n[TEX_LOOK_US] / 1e3,
        if n[TEX_LOOKS] > 0.0 { n[TEX_LOOK_US] / n[TEX_LOOKS] } else { 0.0 },
        n[TEX_CHANGED],
        notes,
        n[TEX_NOTED_ASKED],
        n[TEX_NOTED_PRINT],
        n[TEX_NOTE_US] / 1e3,
        n[TEX_CUT],
    );
}
/// Times a placed texture's slot was passed over because its memory is not
/// mapped.
pub(crate) static HEAP_TEXTURES_SAME: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_TEXTURES_AWAY: AtomicU64 = AtomicU64::new(0);
/// Slots the pass found up to date already: their texture is uploaded by
/// the draws that read it through a table (it has a staging buffer).
pub(crate) static HEAP_TEXTURES_TABLED: AtomicU64 = AtomicU64::new(0);
/// The queue of textures picked by index at the last pass
/// (`TextureQueue::census`): slots in it, due, waiting for their memory,
/// uploaded in part, and the frames the oldest due one has waited.
pub(crate) static HEAP_TEXTURES_QUEUE: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// Since the start: looks at a slot uploaded in part that found no more of
/// its memory mapped; uploads of textures not all mapped; and of those,
/// the ones whose first page was not there (asked by the first page alone,
/// as before, they counted as not there at all).
pub(crate) static HEAP_TEXTURES_PARTLY: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// Marks the last traced draw as not run on the host.
#[cfg(feature = "diagnostics")]
fn note_dropped(pipeline: usize) {
    crate::pipeline::note_drop(pipeline as This);
    if let Some(last) = FRAME.lock().unwrap_or_else(|e| e.into_inner()).last_mut() {
        last.push_str(" DROPPED");
    }
}

/// Dispatches run on the host so far.
static DISPATCHED: AtomicU64 = AtomicU64::new(0);

pub(crate) fn dispatched() -> u64 {
    DISPATCHED.load(Ordering::Relaxed)
}

/// What a render target or depth view of the host is made from: the host
/// texture, and [`crate::descriptor::RtvRecord::key`].
type TargetKey = (usize, (usize, [u32; 7]));

/// The host address of a root view: its buffer's host copy, or for a
/// constant buffer not 256-byte aligned there (the console needs 16) a
/// copy in upload memory.
/// shortcut: a root view has no size; constant buffers are taken as 64 KiB
/// (cut at their buffer's end), other views as all that is left of their
/// buffer. (They were taken as 1 MiB: 1,452 of the 2,021 mesh vertex
/// streams of a cutscene frame reach further, and what lay past the first
/// megabyte was never brought up to date - meshes without bodies, exploded
/// triangles. `VICTORY_ROOT_VIEW_MB` sets a limit again.)
fn root_view(list: &HostList, address: u64, srv: bool) -> Option<u64> {
    static LIMIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let limit = *LIMIT.get_or_init(|| {
        std::env::var("VICTORY_ROOT_VIEW_MB")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map_or(u64::MAX, |mb| mb << 20)
    });
    let shadow = crate::shadow::find(address, 1)?;
    let len = shadow
        .left(address)
        .min(if srv { limit } else { 1 << 16 });
    let gpu = shadow.gpu(address);
    if srv || gpu % 256 == 0 {
        shadow.refresh(list, address, len);
        #[cfg(feature = "diagnostics")]
        crate::book::root(gpu, len);
        return Some(gpu);
    }
    list.fill_scratch(address as *const u8, len)
}

macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

fn set(roots: &mut Vec<Root>, slot: u32, root: Root) {
    let slot = slot as usize;
    if roots.len() <= slot {
        roots.resize(slot + 1, Root::None);
    }
    roots[slot] = root;
}

/// The pass over the buffer views of `heap` that shaders pick by index
/// ([`State::heap_buffers`]): their host slots are made, and the host copies
/// they show are to be refreshed.
fn heap_buffer_pass(heap: &crate::descriptor::Heap, host: &crate::descriptor::host::HostHeap, frame: u64) -> Vec<crate::host::aside::Refresh> {
    let started = std::time::Instant::now();
    // Per host heap: the host copy and range each slot's buffer view
    // reads, kept from pass to pass. Only the slots written since the
    // last pass are looked at again (83,000 slots a pass otherwise, 0.1 s
    // at best); all of them every 16 passes, because a view of a
    // released resource goes stale without a write, and a slot written
    // before its memory had a host copy is only made then.
    type Ranges = HeapRanges<std::sync::Arc<crate::shadow::Shadow>>;
    static RANGES: std::sync::Mutex<Option<std::collections::HashMap<usize, (u64, Ranges)>>> =
        std::sync::Mutex::new(None);
    let mut kept = RANGES.lock().unwrap_or_else(|e| e.into_inner());
    let (passes, ranges) = kept
        .get_or_insert_with(Default::default)
        .entry(std::ptr::from_ref(host) as usize)
        .or_insert_with(|| (0, HeapRanges(Vec::new())));
    let changed = host.buffer_changes();
    let all = *passes == 0 || (*passes % HEAP_ROUND == 0 && !heap_spread());
    let slots = if all {
        ranges.0.clear();
        host.buffer_slots()
    } else if heap_spread() {
        // The written ones, and this pass's part of the others.
        let (part, parts) = ((*passes % HEAP_ROUND) as u32, HEAP_ROUND as u32);
        ranges.forget_part(part, parts);
        let mut slots = host.buffer_slots_of::<{ HEAP_ROUND as u32 }>(part);
        slots.extend(changed);
        slots
    } else {
        changed
    };
    *passes += 1;
    // Whether the device was there before the pass: a view that removes
    // it is named below.
    static GONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let alive = !GONE.load(Ordering::Relaxed) && crate::descriptor::host::device_removed().is_none();
    let mut unordered = Vec::new();
    /// The title's heap, for the threads that look.
    struct Shared<'a>(&'a crate::descriptor::Heap);
    // SAFETY: a heap is free-threaded (its methods are called by any thread of
    // the title's), and it lives until all of them have looked.
    unsafe impl Sync for Shared<'_> {}
    impl Shared<'_> {
        fn handle(&self, index: u32) -> Option<u64> {
            self.0.handle(index)
        }
    }
    let heap = Shared(heap);
    // What a slot of the title's shows: its copy and range, and whether it is
    // an unordered view.
    let look = |index: u32| {
        // A draw's table's: the draw brings what it reads up to date.
        if host.copied_tabled(index, frame) {
            return None;
        }
        let view = host.mirror(index, heap.handle(index)?, true)?;
        // The copy the slot shows (`buffer_copy`), not the one the
        // view's range alone would find.
        let (shadow, address, len) = crate::descriptor::host::buffer_copy(&view)?;
        #[cfg(feature = "diagnostics")]
        if host.shows(index, &shadow.buffer) == Some(false) {
            HEAP_VIEWS_ELSEWHERE.fetch_add(1, Ordering::Relaxed);
        }
        let written = crate::picked::on() && view_kind(&view) == Some(ResourceType::Uav);
        Some(((shadow, address, address + len), written))
    };
    // Some slots at a time, on several threads.
    const AT_A_TIME: usize = 256;
    let parts: Vec<&[u32]> = slots.chunks(AT_A_TIME).collect();
    let found: Vec<std::sync::OnceLock<Vec<_>>> = parts.iter().map(|_| Default::default()).collect();
    crate::land::each_view(false, parts.len(), &|n| {
        let looked: Vec<_> = parts[n].iter().map(|&index| (index, look(index))).collect();
        // (After each piece while the device lives: a cheap query.)
        if alive
            && let Some(why) = crate::descriptor::host::device_removed()
            && !GONE.swap(true, Ordering::Relaxed)
        {
            let last: Vec<String> = parts[n]
                .iter()
                .filter_map(|&i| crate::descriptor::view(heap.handle(i)?).map(|v| format!("{i}: {v:?}")))
                .map(|s| s.chars().take(200).collect())
                .collect();
            tracing::error!(why, "the host device went while buffer views of the heap were made; perhaps one of: {last:#?}");
            crate::host::log_removal_context();
        }
        let _ = found[n].set(looked);
    });
    for (index, shows) in found.into_iter().filter_map(std::sync::OnceLock::into_inner).flatten() {
        let range = shows.map(|(range, written)| {
            if written {
                unordered.push(range.clone());
            }
            range
        });
        ranges.set(index, range);
    }
    if crate::picked::on() {
        crate::picked::shown(unordered, all);
    }
    #[cfg(feature = "diagnostics")]
    let looked = std::time::Instant::now();
    // Per host copy, the span its picked views cover.
    let mut spans: crate::host::ByCopy<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)> = Default::default();
    let mut views = 0u32;
    for (shadow, from, to) in ranges.ranges() {
        views += 1;
        let key = std::sync::Arc::as_ptr(shadow) as usize;
        let span = spans.entry(key).or_insert_with(|| (shadow.clone(), *from, *to));
        span.1 = span.1.min(*from);
        span.2 = span.2.max(*to);
    }
    drop(kept);
    let bytes: u64 = spans.values().map(|s| s.2 - s.1).sum();
    // Memory that is not write-watched is copied whole by every refresh.
    // It was once refreshed only every 120 frames (unmapped pages read
    // one by one cost 14 GB a frame in run 11, before they were
    // remembered): streamed geometry then drew from stale buffers, and
    // the garbage ended runs (the card stopped answering 14-90 frames
    // into the opening cutscene; with every frame it ran on). The pass
    // costs some 30 ms a frame this way.
    static WHOLE: std::sync::Mutex<Option<std::collections::HashMap<usize, u64>>> = std::sync::Mutex::new(None);
    let mut whole = WHOLE.lock().unwrap_or_else(|e| e.into_inner());
    let whole = whole.get_or_insert_with(Default::default);
    let mut found = Vec::with_capacity(spans.len());
    for (shadow, from, to) in spans.values() {
        if shadow.unwatched() {
            // By the copy's number: a copy made where one let go was
            // (`shadow::let_go_idle`) has never been refreshed.
            let key = shadow.id() as usize;
            // `VICTORY_UNWATCHED_FRAMES` sets the interval (1: every frame).
            static EVERY: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
            let every = *EVERY.get_or_init(|| {
                std::env::var("VICTORY_UNWATCHED_FRAMES")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(1)
            });
            match whole.get(&key) {
                Some(&last) if frame < last + every => continue,
                _ => {
                    whole.insert(key, frame);
                }
            }
        }
        found.push((shadow.clone(), *from, (*to).min(*from + shadow.left(*from))));
    }
    #[cfg(feature = "diagnostics")]
    let refreshed = std::time::Instant::now();
    crate::watch::look_at_holes();
    #[cfg(feature = "diagnostics")]
    for (sum, time) in HEAP_SPLIT.iter().zip([looked - started, refreshed - looked]) {
        sum.fetch_add(time.as_nanos() as u64, Ordering::Relaxed);
    }
    static LOGGED: AtomicU64 = AtomicU64::new(0);
    // The first pass and every growth of the set by half.
    let seen = LOGGED.load(Ordering::Relaxed);
    if u64::from(views) > seen + seen / 2 {
        LOGGED.store(u64::from(views), Ordering::Relaxed);
        tracing::info!(
            slots = slots.len(),
            views,
            copies = spans.len(),
            mb = bytes >> 20,
            ms = started.elapsed().as_millis(),
            "buffer views of the heap made ready for shaders that pick them by index"
        );
    }
    found
}

impl State {
    pub(crate) fn reset(&mut self, pipeline: This) {
        self.seen.count();
        *self = State::default();
        self.pipeline = pipeline as usize;
    }

    /// The title's topology; console-only ones become host lists (see
    /// [`crate::primitive`]).
    pub(crate) fn set_topology(&mut self, list: &HostList, topology: u32) {
        self.topology = topology;
        self.topology_set = true;
        let host = match topology {
            RECTANGLES => 4,
            TRIANGLE_FAN | LINE_LOOP | QUADS | QUAD_STRIP => {
                once!(topology, "console topology drawn as a triangle list");
                4
            }
            t => t,
        };
        // SAFETY: an open list.
        unsafe {
            list.list
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY(host as i32))
        };
    }

    pub(crate) fn set_pipeline(&mut self, pipeline: This) {
        self.pipeline = pipeline as usize;
    }

    pub(crate) fn set_heaps(&mut self, heaps: &[This]) {
        self.heaps = [0; 2];
        for &h in heaps {
            if !h.is_null() {
                let samplers = crate::descriptor::heap(h).samplers();
                self.heaps[usize::from(samplers)] = h as usize;
            }
        }
    }

    fn roots(&mut self, compute: bool) -> &mut Vec<Root> {
        if compute {
            &mut self.compute
        } else {
            &mut self.graphics
        }
    }

    pub(crate) fn set_table(&mut self, compute: bool, slot: u32, handle: u64) {
        set(self.roots(compute), slot, Root::Table(handle));
    }

    pub(crate) fn set_view(&mut self, compute: bool, slot: u32, address: u64) {
        set(self.roots(compute), slot, Root::View(address));
    }

    pub(crate) fn set_constants(&mut self, compute: bool, slot: u32, values: &[u32], offset: u32) {
        let roots = self.roots(compute);
        let s = slot as usize;
        if !matches!(roots.get(s), Some(Root::Constants(_))) {
            set(roots, slot, Root::Constants(Vec::new()));
        }
        if let Root::Constants(c) = &mut roots[s] {
            let end = offset as usize + values.len();
            if c.len() < end {
                c.resize(end, 0);
            }
            c[offset as usize..end].copy_from_slice(values);
        }
    }

    pub(crate) fn set_vertex_buffers(&mut self, start: u32, views: &[VertexView]) {
        for (i, v) in views.iter().enumerate() {
            if let Some(slot) = self.vertex.get_mut(start as usize + i) {
                *slot = *v;
            }
        }
    }

    pub(crate) fn clear_vertex_buffers(&mut self, start: u32, count: u32) {
        for slot in self.vertex.iter_mut().skip(start as usize).take(count as usize) {
            *slot = VertexView::default();
        }
    }

    pub(crate) fn set_index_buffer(&mut self, view: Option<&IndexView>) {
        self.index = view.copied().unwrap_or_default();
    }

    /// Render targets and depth, set on the host list at once, unless it has
    /// the same ones already: the title sets the same targets again and
    /// again, each time a host view per target and a call of the driver
    /// (25,662 times in a frame of another fork). `VICTORY_BIND_CACHE=0`
    /// sets them every time.
    pub(crate) fn set_targets(&mut self, list: &HostList, handles: &[u64], depth: u64) {
        victory_core::fastboot::note_render_targets();
        let Some(host) = crate::host::host() else {
            return;
        };
        self.target_handles.clear();
        self.target_handles.extend_from_slice(handles);
        self.depth_handle = depth;
        self.targets_set = true;
        self.targets.clear();
        let mut views = Vec::with_capacity(handles.len());
        let mut keys = Vec::with_capacity(handles.len());
        for &h in handles {
            let Some(record) = crate::descriptor::rtv_record(h) else {
                once!(
                    handle = format_args!("{h:#x}"),
                    "render target without a recorded view"
                );
                continue;
            };
            let Some(texture) = crate::resource::host_resource(record.resource) else {
                // A typed null view (or a target without a host copy) still
                // takes its slot: left out, the next live target would move
                // into it and the pixel shader's outputs reach the wrong
                // targets.
                // shortcut: a view without a description or a format has no
                // null view to stand for it and is left out, as before.
                let null = record
                    .desc()
                    .filter(|d| d.Format.0 != 0 && d.ViewDimension.0 != 0);
                if let Some(desc) = null {
                    views.push((None, Some(desc)));
                    keys.push((0, record.key()));
                }
                continue;
            };
            self.targets.push(record.resource as usize);
            #[cfg(feature = "diagnostics")]
            crate::capture::note_target(record.resource);
            views.push((Some(texture), record.desc()));
            keys.push((texture.as_raw() as usize, record.key()));
        }
        self.depth = 0;
        self.depth_state = DEPTH_WRITE;
        let dsv = crate::descriptor::dsv_record(depth).and_then(|record| {
            let texture = crate::resource::host_resource(record.resource)?;
            self.depth = record.resource as usize;
            self.depth_state = depth_state(texture, record.depth_desc().as_ref());
            if crate::resource::depth_and_unordered(record.resource) {
                crate::resource::DEPTH_UNORDERED[1].fetch_add(1, Ordering::Relaxed);
            }
            #[cfg(feature = "diagnostics")]
            crate::capture::note_target(record.resource);
            Some((texture, record))
        });
        // The formats of the host views, for the draws' pipelines (before
        // the bind cache below, which can return early).
        let mut formats = [0u32; 9];
        for (i, (texture, desc)) in views.iter().take(8).enumerate() {
            formats[i] = bound_format(*texture, desc.as_ref().map(|d| d.Format));
        }
        if let Some((texture, record)) = dsv.as_ref() {
            formats[8] = bound_format(Some(*texture), record.depth_desc().as_ref().map(|d| d.Format));
        }
        self.target_formats = formats;
        #[cfg(feature = "diagnostics")]
        if crate::draw_census::on() {
            self.census_targets = census_targets(handles, depth);
        }
        let now = (keys, dsv.as_ref().map(|(texture, record)| (texture.as_raw() as usize, record.key())));
        static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *CACHE.get_or_init(|| std::env::var("VICTORY_BIND_CACHE").map_or(true, |v| v != "0"))
            && self.host_targets.as_ref() == Some(&now)
        {
            return;
        }
        self.host_targets = Some(now);
        let rtvs: Vec<_> = views.iter().map(|(texture, desc)| host.rtv(*texture, desc.as_ref())).collect();
        let dsv = dsv.map(|(texture, record)| host.dsv(texture, record.depth_desc().as_ref()));
        // SAFETY: an open list; the views were just made.
        unsafe {
            list.list.OMSetRenderTargets(
                rtvs.len() as u32,
                (!rtvs.is_empty()).then_some(rtvs.as_ptr()),
                false,
                dsv.as_ref().map(std::ptr::from_ref),
            )
        };
    }

    /// Viewports, scissors, the blend factor and the stencil reference: set
    /// on the host list at once, and kept for [`State::replay`].
    pub(crate) fn set_viewports(&mut self, list: &HostList, viewports: &[D3D12_VIEWPORT]) {
        #[cfg(feature = "diagnostics")]
        if let Some(v) = viewports.first() {
            crate::host::spans::viewport(v.Width as u32, v.Height as u32);
        }
        self.viewports.clear();
        self.viewports.extend_from_slice(viewports);
        crate::draw::viewports(list, viewports);
    }

    pub(crate) fn set_scissors(&mut self, list: &HostList, rects: &[RECT]) {
        self.scissors.clear();
        self.scissors.extend_from_slice(rects);
        if scissor_test() {
            // The experiment: every rectangle the title sets is widened to
            // the largest target there is, so nothing is cut by one. What
            // the listing shows (`op_text`) stays the title's own.
            let full = RECT {
                left: 0,
                top: 0,
                right: 16384,
                bottom: 16384,
            };
            crate::draw::scissors(list, &vec![full; rects.len()]);
            return;
        }
        crate::draw::scissors(list, rects);
    }

    pub(crate) fn set_blend_factor(&mut self, list: &HostList, factor: Option<&[f32; 4]>) {
        self.blend = factor.copied();
        crate::draw::blend_factor(list, factor);
    }

    pub(crate) fn set_stencil_ref(&mut self, list: &HostList, reference: u32) {
        self.stencil = Some(reference);
        crate::draw::stencil_ref(list, reference);
    }

    pub(crate) fn set_depth_bounds(&mut self, list: &HostList, min: f32, max: f32) {
        self.depth_bounds = Some([min, max]);
        crate::draw::depth_bounds(list, min, max);
    }

    /// `list` is a new host list that continues the title's list (it was
    /// cut at a wait for a memory value, `crate::list::cut`): a new host
    /// list has nothing set, so what the title set so far is set again.
    /// The pipeline, the root signatures and the heaps are set by the next
    /// draw or dispatch (`bind`, which is told here that the host list has
    /// none); root arguments, vertex and index buffers are set by every
    /// draw anyway. The dynamic descriptor slots and the tables made in
    /// them stay: the parts before the cut have not run yet, and they are
    /// given back when the title's list is reset.
    /// shortcut: the render target views are made again from the handles'
    /// descriptors as they are now, not as they were when the title set
    /// the targets (a descriptor rewritten in between names another view).
    pub(crate) fn replay(&mut self, list: &HostList) {
        self.host_pipeline = 0;
        self.host_roots = [0; 2];
        self.host_heaps = [0; 2];
        if self.topology_set {
            self.set_topology(list, self.topology);
        }
        self.host_targets = None;
        if self.targets_set {
            let handles = std::mem::take(&mut self.target_handles);
            self.set_targets(list, &handles, self.depth_handle);
        }
        if !self.viewports.is_empty() {
            crate::draw::viewports(list, &self.viewports);
        }
        if !self.scissors.is_empty() {
            let rects = std::mem::take(&mut self.scissors);
            self.set_scissors(list, &rects);
        }
        if let Some(factor) = self.blend {
            crate::draw::blend_factor(list, Some(&factor));
        }
        if let Some(reference) = self.stencil {
            crate::draw::stencil_ref(list, reference);
        }
        if let Some([min, max]) = self.depth_bounds {
            crate::draw::depth_bounds(list, min, max);
        }
    }

    /// The user-data value of a root argument, as translated shaders read
    /// it: a table's byte offset in its heap, a constant's value.
    fn user_value(&self, compute: bool, slot: u8, root: RootType, dword: u32) -> u32 {
        match (self.roots_ref(compute).get(usize::from(slot)), root) {
            (Some(Root::Table(handle)), RootType::Table) => match self.heap_of(*handle) {
                Some(heap) => (handle - heap.start) as u32,
                None => {
                    once!(
                        handle = format_args!("{handle:#x}"),
                        "descriptor table outside the bound heaps"
                    );
                    0
                }
            },
            (Some(Root::Constants(c)), RootType::Constants) => {
                c.get(dword as usize).copied().unwrap_or(0)
            }
            // The host's own ([`Self::host_word`]): no root argument.
            (_, RootType::Other(_)) => 0,
            _ => {
                once!(
                    slot,
                    ?root,
                    "a shader reads a root argument the title did not set"
                );
                0
            }
        }
    }

    /// A user-data dword the host computes for a translated shader
    /// (`victory_shader::emit::USER_MEMORY_BASE`, `USER_VIEW_ADDRESS`).
    fn host_word(
        &self,
        compute: bool,
        kind: u32,
        slot: u8,
        dword: u32,
        memory: Option<&crate::memory::Ready>,
    ) -> u32 {
        use victory_shader::emit::{USER_MEMORY_BASE, USER_ROOT_ADDRESS, USER_VIEW_ADDRESS, USER_VIEW_BIAS};
        if kind == USER_MEMORY_BASE {
            return memory.map_or(0, |m| m.base);
        }
        if kind == victory_shader::emit::USER_THREAD_LIMIT {
            return self.limits.map_or(u32::MAX, |l| l[dword.min(2) as usize]);
        }
        // All of every group, unless the dispatch says otherwise.
        if kind == victory_shader::emit::USER_DISPATCH_THREADS_X {
            return 0;
        }
        // Whether a trace program's rays all miss (`crate::hit_fallback`).
        if kind == victory_shader::emit::USER_RT_MISS {
            return u32::from(crate::pipeline::rays_miss(self.pipeline as This));
        }
        if kind == USER_ROOT_ADDRESS || kind == USER_ROOT_ADDRESS + 1 {
            return match self.roots_ref(compute).get(usize::from(slot)) {
                Some(&Root::View(address)) if kind == USER_ROOT_ADDRESS => address as u32,
                Some(&Root::View(address)) => (address >> 32) as u32,
                _ => 0,
            };
        }
        if kind == USER_VIEW_BIAS {
            // The view begins on 16 bytes of the copy the address finds
            // (`root_uav`, `root_srv_table`).
            // shortcut: found again here, not taken from the list's slot.
            return match self.roots_ref(compute).get(usize::from(slot)) {
                Some(&Root::View(address)) => crate::shadow::find(address, 1).map_or(0, |s| {
                    // SAFETY: a live buffer.
                    let base = unsafe { s.buffer.GetGPUVirtualAddress() };
                    ((s.gpu(address) - base) & 15) as u32
                }),
                _ => 0,
            };
        }
        if kind != USER_VIEW_ADDRESS && kind != USER_VIEW_ADDRESS + 1 {
            once!(kind, "a shader reads a host value this build does not know");
            return 0;
        }
        let address = self.view_address(compute, slot, dword);
        if address == 0 {
            // The first few say what lies there instead.
            static SAID: AtomicU64 = AtomicU64::new(0);
            if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
                let view = match self.roots_ref(compute).get(usize::from(slot)) {
                    Some(&Root::Table(table)) => crate::descriptor::view(table + u64::from(dword) * 4),
                    _ => None,
                };
                tracing::warn!(slot, dword, ?view, "a shader takes the address of a buffer view that is not there: it reads 0");
            }
        }
        if kind == USER_VIEW_ADDRESS {
            address as u32
        } else {
            (address >> 32) as u32
        }
    }

    /// The title address the view at dword `dword` of the table in root
    /// slot `slot` starts at, 0 without one.
    fn view_address(&self, compute: bool, slot: u8, dword: u32) -> u64 {
        match self.roots_ref(compute).get(usize::from(slot)) {
            Some(&Root::Table(table)) => crate::descriptor::view(table + u64::from(dword) * 4)
                .and_then(|view| crate::descriptor::host::view_address(&view))
                .unwrap_or(0),
            _ => 0,
        }
    }

    /// For a shader that reads title memory by address
    /// ([`crate::memory`]): its directory, fault notes and view slots,
    /// with the pages made ready of the root views the list has set and of
    /// the views whose addresses it takes (`t`: the ray-tracing structures
    /// it walks).
    fn memory_ready(
        &self,
        list: &HostList,
        t: &crate::pipeline::Translated,
        compute: bool,
        use_: crate::memory::Use,
    ) -> Option<crate::memory::Ready> {
        let heap = match self.heaps[0] {
            0 => None,
            h => crate::descriptor::heap(h as This).host(),
        }?;
        let (mut addresses, mut constants) = (Vec::new(), Vec::new());
        // (What it may write: its root views of unordered access.)
        let written: Vec<u64> = t
            .used
            .iter()
            .filter(|u| u.kind == ResourceType::Uav && u.root == RootType::Descriptor)
            .filter_map(|u| match self.roots_ref(compute).get(usize::from(u.slot)) {
                Some(&Root::View(address)) => Some(address),
                _ => None,
            })
            .collect();
        for root in self.roots_ref(compute) {
            match root {
                // (Of a program that only walks structures, the structures'
                // views below: its root views are constants and tables.)
                Root::View(address) if use_ != crate::memory::Use::Reads => addresses.push(*address),
                Root::Constants(values) => constants.extend_from_slice(values),
                _ => {}
            }
        }
        for u in &t.host.user_data {
            if u.root == RootType::Other(victory_shader::emit::USER_VIEW_ADDRESS) {
                addresses.push(self.view_address(compute, u.slot, u.dword));
            }
        }
        crate::memory::ready(list, heap, &addresses, &written, &constants, use_, t.threads)
    }

    /// The bound heap holding `handle`.
    fn heap_of(&self, handle: u64) -> Option<&'static crate::descriptor::Heap> {
        self.heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| h.index(handle).is_some())
    }

    /// Brings the host list up to date for a draw; false if the draw cannot
    /// run on the host.
    fn prepare(&mut self, list: &HostList, indexed: bool) -> bool {
        self.prepare_for(list, indexed, false)
    }

    /// As [`State::prepare`], for draws (`mesh` false) or mesh dispatches.
    fn prepare_for(&mut self, list: &HostList, indexed: bool, mesh: bool) -> bool {
        #[cfg(feature = "diagnostics")]
        if crate::draw_census::on() { self.census_no_pipeline = false; }
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            return false;
        }
        let Some(p) = crate::pipeline::host_pipeline_for(self.pipeline as This, &self.target_formats) else {
            #[cfg(feature = "diagnostics")]
            if crate::draw_census::on() { self.census_no_pipeline = true; }
            return false;
        };
        if p.compute || p.mesh != mesh {
            once!(mesh, "a draw or mesh dispatch with another kind of pipeline");
            return false;
        }
        if p.rects && self.topology != RECTANGLES {
            // Its geometry stage would turn each triangle into a rectangle.
            once!("a rectangle pipeline drawn with another topology");
        }
        self.prepare_with(list, p, indexed)
    }

    /// [`State::prepare_for`] with the host pipeline found: binds it and
    /// what it reads, the vertex and index buffers and the targets' states.
    fn prepare_with(&mut self, list: &HostList, p: &HostPipeline, indexed: bool) -> bool {
        if !self.bind(list, p, false) {
            return false;
        }
        // The title's sky dome, for the stand-in for the indirect light.
        if crate::ambient::watches_sky()
            && p.stages.iter().any(|s| s.shader.ambient == Some(crate::ambient::Role::Sky))
            && let Some(&sky) = self.targets.first()
        {
            crate::ambient::sky_drawn(sky);
        }
        let l = &list.list;
        // Vertex buffers the input layout reads.
        let mut views = [D3D12_VERTEX_BUFFER_VIEW::default(); 32];
        let mut count = 0;
        for (slot, (view, &v)) in views.iter_mut().zip(&self.vertex).enumerate() {
            if p.slots & 1 << slot == 0 {
                continue;
            }
            count = slot + 1;
            if v.address == 0 || v.size == 0 {
                continue;
            }
            let Some(shadow) = crate::shadow::find_any(v.address, u64::from(v.size)) else {
                continue;
            };
            shadow.refresh(list, v.address, u64::from(v.size));
            *view = D3D12_VERTEX_BUFFER_VIEW {
                BufferLocation: shadow.gpu(v.address),
                SizeInBytes: v.size.min(u32::try_from(shadow.left(v.address)).unwrap_or(u32::MAX)),
                StrideInBytes: v.stride,
            };
        }
        // SAFETY: an open list; the views name live host buffers.
        unsafe {
            if count > 0 {
                l.IASetVertexBuffers(0, Some(&views[..count]));
            }
        }
        if indexed {
            let v = self.index;
            let Some(shadow) = crate::shadow::find_any(v.address, u64::from(v.size)) else {
                return false;
            };
            shadow.refresh(list, v.address, u64::from(v.size));
            let view = D3D12_INDEX_BUFFER_VIEW {
                BufferLocation: shadow.gpu(v.address),
                SizeInBytes: v.size.min(u32::try_from(shadow.left(v.address)).unwrap_or(u32::MAX)),
                Format: DXGI_FORMAT(v.format as i32),
            };
            // SAFETY: an open list; the view names a live host buffer.
            unsafe { l.IASetIndexBuffer(Some(&view)) };
        }
        const RENDER_TARGET: u32 = 0x4;
        for &t in &self.targets {
            crate::list::ensure_state(list, t as This, RENDER_TARGET);
        }
        if self.depth != 0 {
            // A depth texture shaders also write: what they wrote, first.
            list.twin_use(self.depth as This, false, true);
            // A view that writes neither plane keeps the texture readable:
            // the depth read state, together with the shader read states
            // if this draw's shaders read the same texture (the write state
            // put it out of the state those views need, and a move to it
            // and back for every such draw).
            let state = if self.depth_state == DEPTH_READ {
                let (tested, read) = TESTED_DEPTH.get();
                if read && tested == self.depth {
                    DEPTH_READ | SHADER_RESOURCE
                } else {
                    DEPTH_READ
                }
            } else {
                DEPTH_WRITE
            };
            crate::list::ensure_state(list, self.depth as This, state);
        }
        true
    }

    /// A descriptor a shader reads through a table: its host slot made if
    /// it changed, constant data copied, textures made readable.
    /// What draws and dispatches share: heaps, our root signature, the
    /// pipeline, and per stage the user data, root views and the
    /// descriptors its tables hold.
    /// False if the draw or dispatch must not run: a root SRV it reads
    /// could not be given a view.
    pub(crate) fn bind(&mut self, list: &HostList, p: &HostPipeline, compute: bool) -> bool {
        crate::gpu_passes::op(&list.passes, &list.list, p);
        let l = &list.list;
        // Textures picked by index, before anything asks for them.
        let is_bake = !compute && self.is_bake_draw(p);
        if !(is_bake && crate::fixes::bake_flush() && self.bake_uploads(p)) {
            let began = is_bake.then(std::time::Instant::now);
            self.early_textures(list, compute, is_bake, None);
            if let Some(began) = began {
                let waited_ms = began.elapsed().as_millis() as u64;
                // The bake's named slots must be ready even if the pass returned early.
                self.bake_sources(list, p, waited_ms, None);
            }
        }
        if crate::host::walls_trace() {
            self.walls_census(p, compute);
        }
        // A list without a view heap: one of the title's for the views the
        // host itself puts into heap slots.
        if self.heaps[0] == 0
            && p.stages.iter().any(|s| !s.root_uavs.is_empty() || !s.root_srvs.is_empty())
            && let Some(heap) = crate::descriptor::lent_heap()
        {
            once!("a dispatch without a view heap that needs one gets the title's");
            self.heaps[0] = heap;
        }
        // Heaps first: a root signature with directly indexed heaps must be
        // set after them.
        if self.host_heaps != self.heaps {
            let heaps: Vec<Option<ID3D12DescriptorHeap>> = self
                .heaps
                .iter()
                .filter(|&&h| h != 0)
                .filter_map(|&h| crate::descriptor::heap(h as This).host())
                .map(|h| Some(h.heap.clone()))
                .collect();
            heaps.iter().flatten().for_each(|h| list.keep(h));
            // SAFETY: an open list and shader-visible heaps.
            unsafe { l.SetDescriptorHeaps(&heaps) };
            self.host_heaps = self.heaps;
            self.host_roots = [0; 2];
        }
        // The depth target a draw only tests, for the views of it that the
        // draw's shaders read (`readable`).
        let tested = if !compute && self.depth_state == DEPTH_READ {
            self.depth
        } else {
            0
        };
        TESTED_DEPTH.set((tested, false));
        let root = p.root.as_raw() as usize;
        if self.host_roots[usize::from(compute)] != root {
            // SAFETY: an open list and a live root signature.
            unsafe {
                if compute {
                    l.SetComputeRootSignature(&p.root);
                } else {
                    l.SetGraphicsRootSignature(&p.root);
                }
            }
            self.host_roots[usize::from(compute)] = root;
        }
        // By host object: a title pipeline released and another made at its
        // address is another host pipeline (the list keeps the old one).
        // This also distinguishes a thread-limited twin; the root above is compared
        // by host object too, and every user-data word below is uploaded on every bind.
        if self.host_pipeline != p.pso.as_raw() as usize {
            // SAFETY: an open list and a live pipeline.
            unsafe { l.SetPipelineState(&p.pso) };
            self.host_pipeline = p.pso.as_raw() as usize;
            // The title may release the pipeline before it submits the list.
            list.bind_pipeline(&p.name, &p.pso, &p.root);
        }
        for stage in &p.stages {
            let t = stage.translated();
            STORES.set(t.stores);
            if t.stores && crate::picked::on() && crate::picked::picks(&stage.shader, &t.picks) {
                crate::picked::runs_in(list);
            }
            let made = self.tables(
                list,
                &t.used,
                &t.host.root_indexed_views,
                &t.host.half_views,
                compute,
            );
            STORES.set(true);
            if made.iter().any(|m| m.1 == u32::MAX) {
                once!("a draw whose descriptor table found no free slots is dropped");
                return false;
            }
            if stage.shader.ambient.is_some_and(|r| r != crate::ambient::Role::Sky) {
                self.ambient_tables.clear();
                self.ambient_tables.extend(made.iter().copied());
            }
            // What the shader stores through root views and raw addresses is
            // copied back into title memory afterwards.
            let writes = (t.stores || !write_skip())
                && !crate::pipeline::builder_quarantined(self.pipeline as This);
            // Title memory by address: what the shader finds it by.
            let memory = if t.host.root_srvs.contains(&victory_shader::emit::SLOT_MEMORY) {
                // Only through a store by address: what it stores through
                // views is declared with them (fxceless #916; its copies are
                // given as written only to a shader that can store by
                // address. `VICTORY_STORES_BY_ADDRESS_ONLY=0`: to every
                // shader that can store, as before).
                let by_address = t.stores_by_address || !crate::pipeline::stores_by_address_only();
                let use_ = if crate::pipeline::is_builder(self.pipeline as This) || writes && by_address {
                    crate::memory::Use::Builds { back: writes }
                } else {
                    crate::memory::Use::Reads
                };
                let Some(ready) = self.memory_ready(list, &t, compute, use_) else {
                    once!("a shader that reads title memory by address without a view heap to hold its views: the draw is dropped");
                    return false;
                };
                Some(ready)
            } else {
                None
            };
            if let Some((param, dwords)) = stage.user_data {
                // (A root signature holds 64 dwords.)
                let mut room = [0u32; 64];
                let mut more = Vec::new();
                let values: &mut [u32] = match room.get_mut(..dwords as usize) {
                    Some(values) => values,
                    None => {
                        more.resize(dwords as usize, 0);
                        &mut more
                    }
                };
                for u in &t.host.user_data {
                    if let RootType::Other(kind) = u.root {
                        values[u.index as usize] =
                            self.host_word(compute, kind, u.slot, u.dword, memory.as_ref());
                        continue;
                    }
                    let fresh = made
                        .iter()
                        .find(|m| m.0 == u.slot && u.root == RootType::Table);
                    values[u.index as usize] = match fresh {
                        Some(&(_, offset)) => offset,
                        None => self.user_value(compute, u.slot, u.root, u.dword),
                    };
                }
                #[cfg(feature = "diagnostics")]
                {
                    self.user.clear();
                    self.user.extend_from_slice(values);
                }
                // SAFETY: an open list; `values` covers the parameter.
                unsafe {
                    if compute {
                        l.SetComputeRoot32BitConstants(param, dwords, values.as_ptr().cast(), 0);
                    } else {
                        l.SetGraphicsRoot32BitConstants(param, dwords, values.as_ptr().cast(), 0);
                    }
                }
            }
            for (views, srv) in [(&stage.root_cbvs, false), (&stage.root_srvs, true)] {
                for &(slot, param) in views {
                    if srv && slot == victory_shader::emit::SLOT_MEMORY {
                        // Ours: the directory of title memory by address.
                        if let Some(m) = &memory {
                            // SAFETY: an open list; the directory lives as
                            // long as the process and the list holds it.
                            unsafe {
                                if compute {
                                    l.SetComputeRootShaderResourceView(param, m.directory);
                                } else {
                                    l.SetGraphicsRootShaderResourceView(param, m.directory);
                                }
                            }
                        }
                        continue;
                    }
                    if srv && slot == victory_shader::emit::SLOT_STRIDES {
                        // Ours, not the title's: the shader picks buffers
                        // from the view heap by an index it computes.
                        match self.heap_buffers(list) {
                            // SAFETY: an open list; the table lives as long
                            // as the heap the list holds.
                            Some(gpu) => unsafe {
                                if compute {
                                    l.SetComputeRootShaderResourceView(param, gpu);
                                } else {
                                    l.SetGraphicsRootShaderResourceView(param, gpu);
                                }
                            },
                            None => once!("a shader picks buffers from a view heap that is not set"),
                        }
                        continue;
                    }
                    let tabled = srv && crate::pipeline::host::bounded_root_srvs();
                    let Some(&Root::View(address)) = self.roots_ref(compute).get(usize::from(slot))
                    else {
                        once!(slot, "a shader reads a root view the title did not set");
                        // A table left unset is undefined: a null view.
                        if tabled && !self.root_srv_table(list, None, param, compute, false) {
                            return false;
                        }
                        continue;
                    };
                    if srv && crate::port_cbv::root(&t.used, slot) {
                        if !self.raw_cbv_root(list, address, param, compute, tabled) { return false; }
                        continue;
                    }
                    // The shader adds the bytes a raw view begins early by.
                    let biased = srv
                        && t.host.user_data.iter().any(|u| {
                            u.slot == slot
                                && u.root == RootType::Other(victory_shader::emit::USER_VIEW_BIAS)
                        });
                    if tabled {
                        if !self.root_srv_table(list, Some(address), param, compute, biased) {
                            return false;
                        }
                        continue;
                    }
                    let Some(mut gpu) = root_view(list, address, srv) else {
                        continue;
                    };
                    if biased {
                        gpu -= u64::from(self.host_word(
                            compute,
                            victory_shader::emit::USER_VIEW_BIAS,
                            slot,
                            0,
                            None,
                        ));
                    }
                    // SAFETY: an open list; the address is in live memory.
                    unsafe {
                        match (compute, srv) {
                            (false, false) => l.SetGraphicsRootConstantBufferView(param, gpu),
                            (false, true) => l.SetGraphicsRootShaderResourceView(param, gpu),
                            (true, false) => l.SetComputeRootConstantBufferView(param, gpu),
                            (true, true) => l.SetComputeRootShaderResourceView(param, gpu),
                        }
                    }
                }
            }
            for &(slot, param) in &stage.root_uavs {
                if slot == victory_shader::emit::SLOT_PAIR_DEBUG {
                    // Ours: the program's paired-meeting counters (`VICTORY_WAVE_PAIRS_DEBUG`).
                    if let Some(gpu) = crate::pair_debug::address(&stage.shader.hash) {
                        // SAFETY: an open list; the buffer lives as long as the process.
                        unsafe {
                            if compute {
                                l.SetComputeRootUnorderedAccessView(param, gpu);
                            } else {
                                l.SetGraphicsRootUnorderedAccessView(param, gpu);
                            }
                        }
                    }
                    continue;
                }
                if slot == victory_shader::emit::SLOT_FAULTS {
                    // Ours: where shaders note the pages they found empty.
                    if let Some(m) = &memory {
                        // SAFETY: an open list; the buffer lives as long as
                        // the process and the list holds it.
                        unsafe {
                            if compute {
                                l.SetComputeRootUnorderedAccessView(param, m.faults);
                            } else {
                                l.SetGraphicsRootUnorderedAccessView(param, m.faults);
                            }
                        }
                    }
                    continue;
                }
                let address = match self.roots_ref(compute).get(usize::from(slot)) {
                    Some(&Root::View(address)) => Some(address),
                    _ => {
                        once!(slot, "a shader writes through a root view the title did not set");
                        None
                    }
                };
                if !self.root_uav(list, address, param, compute, writes) {
                    return false;
                }
            }
        }
        // Depth textures it writes through unordered access: their colour
        // twins hold what they lack from here on.
        list.twins_written();
        true
    }

    /// Binds a root UAV: a raw unordered access view of the title buffer's
    /// host copy from `address` on, as a one-view table (a null view
    /// without an address, without a host copy shaders can write, or at an
    /// address not on 16 bytes), or as a root descriptor with
    /// `VICTORY_ROOT_SRV_DIRECT=1` (the dispatch is dropped then if there
    /// is nothing to bind). With `writes`, what the shader stored is copied
    /// back into title memory when the list has run. False if the draw
    /// must be dropped.
    /// shortcut: a root view has no size: the view, the refresh and the
    /// copy back cover all that is left of the title's buffer
    /// (`VICTORY_ROOT_UAV_MB` sets a limit for all three).
    fn root_uav(
        &mut self,
        list: &HostList,
        address: Option<u64>,
        param: u32,
        compute: bool,
        writes: bool,
    ) -> bool {
        const UNORDERED: i32 = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0;
        static LIMIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let limit = *LIMIT.get_or_init(|| {
            std::env::var("VICTORY_ROOT_UAV_MB")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .map_or(u64::MAX, |mb| mb << 20)
        });
        let find = |a: u64| {
            let s = crate::shadow::find(a, 1)?;
            // SAFETY: a live buffer.
            let flags = unsafe { s.buffer.GetDesc() }.Flags;
            if flags.0 & UNORDERED == 0 {
                once!("a root UAV of a buffer whose host copy shaders cannot write");
                return None;
            }
            Some(s)
        };
        let ready = |a: u64, s: &std::sync::Arc<crate::shadow::Shadow>| {
            let len = s.left(a).min(limit);
            s.refresh(list, a, len);
            if writes {
                #[cfg(feature = "diagnostics")]
                crate::host::wide_write(a, len, self.pipeline);
                s.gpu_writes(list, a, len);
            }
        };
        if !crate::pipeline::host::bounded_root_srvs() {
            let Some((a, s)) = address.and_then(|a| Some((a, find(a)?))) else {
                once!("a root UAV with nothing to bind: the draw is dropped");
                return false;
            };
            ready(a, &s);
            // From the 16 bytes below: the shader adds the rest.
            // SAFETY: a live buffer.
            let base = unsafe { s.buffer.GetGPUVirtualAddress() };
            let gpu = base + ((s.gpu(a) - base) & !15);
            // SAFETY: an open list; the address is in a live buffer.
            unsafe {
                if compute {
                    list.list.SetComputeRootUnorderedAccessView(param, gpu);
                } else {
                    list.list.SetGraphicsRootUnorderedAccessView(param, gpu);
                }
            }
            return true;
        }
        let heap = match self.heaps[0] {
            0 => None,
            h => Some(crate::descriptor::heap(h as This)),
        };
        let Some((heap, host)) = heap.and_then(|h| Some((h, h.host()?))) else {
            once!("a root UAV without a bound view heap: the draw is dropped");
            return false;
        };
        let key = (std::ptr::from_ref(heap) as usize, address.unwrap_or(0));
        let (index, shadow) = match self.root_uav_slots.get(&key) {
            Some((index, shadow)) => (*index, address.zip(shadow.clone())),
            None => {
                let shadow = address.and_then(|a| find(a).map(|s| (a, s)));
                let Some(index) = host.dynamic_or_settle(1) else {
                    return false;
                };
                self.dynamic.push((key.0, host.id(), index, 1));
                if let Some((a, s)) = &shadow {
                    // SAFETY: a live buffer.
                    let base = unsafe { s.buffer.GetGPUVirtualAddress() };
                    let offset = s.gpu(*a) - base;
                    // Raw views start on 16 bytes: from the 16 bytes
                    // below, and the shader adds the rest to its offsets
                    // (`victory_shader::emit::USER_VIEW_BIAS`). (An address
                    // not on 16 bytes got a null view at first: the
                    // builder's counters are at such addresses.)
                    let bias = offset & 15;
                    host.raw_uav_at(index, &s.buffer, offset - bias, s.left(*a).min(limit) + bias);
                }
                if shadow.is_none() {
                    host.null_raw_uav_at(index);
                }
                self.root_uav_slots
                    .insert(key, (index, shadow.as_ref().map(|(_, s)| s.clone())));
                (index, shadow)
            }
        };
        if let Some((a, s)) = &shadow {
            ready(*a, s);
        }
        let handle = host.gpu_handle(index);
        // SAFETY: an open list; the slot is in the bound view heap.
        unsafe {
            if compute {
                list.list.SetComputeRootDescriptorTable(param, handle);
            } else {
                list.list.SetGraphicsRootDescriptorTable(param, handle);
            }
        }
        true
    }

    /// Binds a root SRV as a one-view table
    /// ([`crate::pipeline::host::bounded_root_srvs`]): a raw view of the
    /// title buffer's host copy from `address` to the copy's end, or a null
    /// view (no address, no host copy, or an address not on 16 bytes). One
    /// dynamic slot per address per list, given back with the list's
    /// others. False if no slot could be had or no view heap is bound.
    fn root_srv_table(
        &mut self,
        list: &HostList,
        address: Option<u64>,
        param: u32,
        compute: bool,
        biased: bool,
    ) -> bool {
        let heap = match self.heaps[0] {
            0 => None,
            h => Some(crate::descriptor::heap(h as This)),
        };
        let Some((heap, host)) = heap.and_then(|h| Some((h, h.host()?))) else {
            once!("a root SRV without a bound view heap: the draw is dropped");
            return false;
        };
        // A view that begins early is another view than one that does not
        // (title addresses stay below bit 63).
        let key = (
            std::ptr::from_ref(heap) as usize,
            address.unwrap_or(0) | u64::from(biased) << 63,
        );
        let (index, shadow) = match self.root_srv_slots.get(&key) {
            Some((index, shadow)) => (*index, address.zip(shadow.clone())),
            None => {
                let shadow = address.and_then(|a| crate::shadow::find(a, 1).map(|s| (a, s)));
                let Some(index) = host.dynamic_or_settle(1) else {
                    return false;
                };
                self.dynamic.push((key.0, host.id(), index, 1));
                self.root_srv_slots
                    .insert(key, (index, shadow.as_ref().map(|(_, s)| s.clone())));
                match &shadow {
                    Some((a, s)) => {
                        // SAFETY: a live buffer.
                        let base = unsafe { s.buffer.GetGPUVirtualAddress() };
                        let offset = s.gpu(*a) - base;
                        if biased {
                            // From the 16 bytes below; the shader adds the
                            // rest (`victory_shader::emit::USER_VIEW_BIAS`).
                            let bias = offset & 15;
                            host.raw_at(index, &s.buffer, offset - bias, s.left(*a) + bias);
                        } else if offset.is_multiple_of(16) {
                            host.raw_at(index, &s.buffer, offset, s.left(*a));
                        } else {
                            // Raw views start on 16 bytes; one from the
                            // aligned start would shift every read.
                            once!(
                                address = format_args!("{a:#x}"),
                                "a root SRV not on 16 bytes reads zeros"
                            );
                            host.null_raw_at(index);
                        }
                    }
                    None => host.null_raw_at(index),
                }
                (index, shadow)
            }
        };
        // As for root descriptors (`root_view`): all that is left of the
        // buffer is brought up to date. The first 1 MiB only left what lay
        // past it stale (most mesh vertex streams reach further).
        if let Some((a, s)) = &shadow {
            s.refresh(list, *a, s.left(*a));
        }
        let handle = host.gpu_handle(index);
        // SAFETY: an open list; the slot is in the bound view heap.
        unsafe {
            if compute {
                list.list.SetComputeRootDescriptorTable(param, handle);
            } else {
                list.list.SetGraphicsRootDescriptorTable(param, handle);
            }
        }
        true
    }

    /// Known converted root CBV: preserve the CB's 64 KiB bound, even
    /// though translation now binds it as an SRV. Copy fallback remains valid
    /// raw data. In-place use requires BOTH placement switches explicitly.
    fn raw_cbv_root(&mut self, list: &HostList, address: u64, param: u32, compute: bool, tabled: bool) -> bool {
        let heap = if tabled {
            let h = self.heaps[0];
            if h == 0 { return false; }
            let heap = crate::descriptor::heap(h as This);
            let Some(host) = heap.host() else { return false };
            Some((h, host))
        } else { None };
        let key = (heap.map_or(0, |(h, _)| h), address, tabled);
        let remake = self.raw_cbv_roots.get(&key).is_none_or(|r| r.shadow.is_none() && r.epoch != list.epoch());
        if remake {
            let Some(shadow) = crate::shadow::find(address, 1) else {
                crate::port_cbv::fallback();
                return false;
            };
            let len = shadow.left(address).min(1 << 16);
            if len < 4 { crate::port_cbv::fallback(); return false; }
            let gpu = shadow.gpu(address);
            let raw_aligned = gpu.is_multiple_of(if tabled { 16 } else { 4 });
            let (buffer, gpu, source) = if raw_aligned && crate::port_cbv::source_allowed(shadow.in_place()) {
                // A legacy root CBV required a fill only off 256-byte alignment.
                if !gpu.is_multiple_of(256) { crate::port_cbv::avoided(len, shadow.in_place()); }
                (shadow.buffer.clone(), gpu, Some(shadow))
            } else {
                crate::port_cbv::fallback();
                let Some((buffer, gpu, to)) = list.scratch_held(len) else { return false };
                list.defer_fill(to, address as *const u8, len as usize);
                (buffer, gpu, None)
            };
            let index = if let Some((h, host)) = heap {
                let Some(index) = host.dynamic_or_settle(1) else { return false };
                // SAFETY: a live buffer, retained by its slot and this list.
                let offset = gpu - unsafe { buffer.GetGPUVirtualAddress() };
                host.raw_at(index, &buffer, offset, len);
                self.dynamic.push((h, host.id(), index, 1));
                Some(index)
            } else { None };
            list.keep(&buffer);
            self.raw_cbv_roots.insert(key, RawCbvRoot { gpu, index, shadow: source, len, epoch: list.epoch() });
        }
        let root = &self.raw_cbv_roots[&key];
        if let Some(shadow) = &root.shadow { shadow.refresh(list, address, root.len); }
        // SAFETY: this list retains the resource/slot until completion/reset;
        // its root signature was built from the same converted shader.
        unsafe {
            match (heap, root.index, compute) {
                (Some((_, host)), Some(index), false) => list.list.SetGraphicsRootDescriptorTable(param, host.gpu_handle(index)),
                (Some((_, host)), Some(index), true) => list.list.SetComputeRootDescriptorTable(param, host.gpu_handle(index)),
                (_, _, false) => list.list.SetGraphicsRootShaderResourceView(param, root.gpu),
                (_, _, true) => list.list.SetComputeRootShaderResourceView(param, root.gpu),
            }
        }
        crate::port_cbv::bound(1);
        true
    }

    /// For a shader that picks buffers from the view heap by an index it
    /// computes (SM 6.6 dynamic resources): the GPU address of the heap's
    /// table of element strides, with every buffer view of the heap given
    /// its host slot and its memory brought up to date when `list` is
    /// submitted. Tables tell us which views a draw reads; nothing tells
    /// us which of the heap's a computed index names, so all of them are
    /// made ready, once per list.
    /// shortcut: the buffers are read, not written: what such a shader
    /// writes through a picked unordered access view stays in the host
    /// copy. A list refreshes them where it first runs such a shader;
    /// title writes recorded later in the same list are not seen.
    fn heap_buffers(&self, list: &HostList) -> Option<u64> {
        let heap = self
            .heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| !h.samplers())?;
        let host = heap.host()?;
        let gpu = host.strides_gpu()?;
        // One key per list, as textures have: no title resource is there.
        const ONCE: usize = usize::MAX - 0x5e;
        if !list.first_use(ONCE) {
            return Some(gpu);
        }
        // The list may outlive the title's heap object, which owns the table.
        if let Some(buffer) = host.strides_buffer() {
            list.keep(buffer);
        }
        // The pass itself once per frame: per list it ran up to 51 times a
        // frame over 81,000 views and 4,100 host copies, 18 s of every
        // frame (2026-11-24, run 11).
        // shortcut: what the title writes into such buffers between lists
        // of one frame is seen a frame late.
        static FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
        let frame = crate::frame::current();
        if FRAME.swap(frame, Ordering::Relaxed) == frame {
            return Some(gpu);
        }
        let started = std::time::Instant::now();
        let mut stage = crate::timeline::span("the heap pass: begun, or done here");
        if crate::host::aside::on() {
            let at = std::ptr::from_ref(heap) as usize;
            list.refreshes_coming(move || {
                crate::descriptor::with_heap(at, |heap| heap.host().map(|host| heap_buffer_pass(heap, host, frame)))
                    .flatten()
                    .unwrap_or_default()
            });
        } else {
            for (shadow, from, to) in heap_buffer_pass(heap, host, frame) {
                shadow.refresh(list, from, to - from);
            }
        }
        #[cfg(feature = "diagnostics")]
        let refreshed = std::time::Instant::now();
        stage.next("the heap pass: textures");
        self.heap_textures(list, heap, host, None);
        stage.end();
        #[cfg(feature = "diagnostics")]
        HEAP_SPLIT[2].fetch_add(refreshed.elapsed().as_nanos() as u64, Ordering::Relaxed);
        HEAP_BUFFER_PASSES.fetch_add(1, Ordering::Relaxed);
        HEAP_BUFFER_MICROS.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        Some(gpu)
    }

    /// Ensures textures claimed by background copy-queue uploads
    /// (`VICTORY_UPLOAD_AHEAD=1`) or deferred behind the `neutral()` gray
    /// stand-in (`VICTORY_SHOW_AFTER=1` / `shows_other`) have finished
    /// uploading and flipped to their real descriptors before a one-shot
    /// decoration bake draw samples them.
    fn flush_for_bake(
        &self,
        list: &HostList,
        host: &crate::descriptor::host::HostHeap,
        mut sync: Option<&mut BakeSync>,
    ) {
        static RESCUED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
        let drained = crate::texture::ahead::drain();
        let mut settled = false;
        let mut flipped = 0usize;
        for _ in 0..4 {
            let need_settle = host.needs_gpu_settle_for_bake();
            if need_settle {
                settled = true;
                crate::host::settle_for_fence();
            }
            flipped += host.texture_views_remade();
            flipped += host.texture_slots_flip();
            if !need_settle || !host.needs_gpu_settle_for_bake() {
                break;
            }
        }
        let pending = host.take_pending_list_flips();
        let mut promoted = 0usize;
        if !pending.is_empty() {
            let this_list = (std::ptr::from_ref(list) as usize, list.epoch());
            let sampled = UsedResource {
                kind: ResourceType::Srv,
                root: RootType::Table,
                table_offset_dwords: 0,
                lower_bound: 0,
                stride: 0,
                dwords: 8,
                user_data: 0,
                slot: 0,
            };
            for item in pending {
                let (origin, index, handle, key) = (item.origin, item.index(), item.handle(), item.key());
                if !host.slot_still_at(handle, key) {
                    continue;
                }
                let Some((view, upload_key)) = host.prepare_bake_slot(index, handle) else {
                    continue;
                };
                if upload_key != key {
                    continue;
                }
                if let View::Placed(_, resource, desc) = &view {
                    let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                    let len = crate::resource::placed_bytes(resource).unwrap_or(1);
                    if crate::texture::mapped_bytes(address as *const u8, len as usize) == 0 {
                        host.restore_pending_list_flip(item);
                        continue;
                    }
                }
                if sync.is_some() || origin != this_list {
                    let placed = crate::descriptor::host::placed_texture(&view);
                    if let Some(&View::Shader(resource, _)) = placed.as_ref().or(Some(&view)) {
                        let resource = resource as This;
                        let texture = crate::resource::host_resource(resource);
                        let title_fills = texture.is_some_and(crate::texture::title_written);
                        let first = match (&placed, &view) {
                            (Some(_), View::Placed(_, _, desc)) => crate::resource::first_mip(desc),
                            _ => 0,
                        };
                        if let (Some(sync), Some(copy)) = (sync.as_deref_mut(), crate::resource::host_copy(resource)) {
                            sync.keep.push(copy);
                        }
                        if title_fills
                            && !crate::texture::ahead::there(resource)
                            && (sync.is_some() || !crate::texture::unchanged(resource, first))
                        {
                            let was_staged = crate::texture::is_staged(resource);
                            readable(list, sampled.kind, &view);
                            let failed = !crate::texture::is_staged(resource) && !crate::texture::unchanged(resource, first);
                            if !was_staged {
                                crate::texture::unstage(resource);
                            }
                            if failed {
                                host.restore_pending_list_flip(item);
                                continue;
                            }
                        }
                    }
                }
                if let Some(sync) = sync.as_deref_mut() {
                    sync.publish.push((index, handle, key));
                } else {
                    let _ = host.mirror(index, handle, true);
                }
                promoted += 1;
            }
        }
        crate::fixes::BAKE_DRAINS.add(drained as u64);
        crate::fixes::BAKE_PROMOTED.add(promoted as u64);
        if drained > 0 || settled || flipped > 0 || promoted > 0 {
            let n = RESCUED[0].fetch_add(1, Ordering::Relaxed) + 1;
            let all_drained = RESCUED[1].fetch_add(drained as u64, Ordering::Relaxed) + drained as u64;
            let all_flipped = RESCUED[2].fetch_add(flipped as u64, Ordering::Relaxed) + flipped as u64;
            let all_promoted = RESCUED[3].fetch_add(promoted as u64, Ordering::Relaxed) + promoted as u64;
            if n.is_power_of_two() {
                tracing::info!(
                    frame = crate::frame::current(),
                    flushes = n,
                    drained_ahead = all_drained,
                    flipped = all_flipped,
                    promoted_from_lists = all_promoted,
                    settled,
                    "flushed deferred texture stand-ins before decoration bake"
                );
            }
        }
    }

    /// Dedicated list and publication order from cool_fox f4b48ad76
    /// (codec_d), via ScarlettPort. Existing budgets and named-slot scan stay.
    fn bake_uploads(&self, p: &HostPipeline) -> bool {
        let Some((_, host)) = self.view_heap() else { return false };
        let Some(gpu) = crate::host::host() else { return false };
        let began = std::time::Instant::now();
        let mut slot = BAKE_UPLOAD.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            match gpu.new_list() {
                Ok(list) => *slot = Some(BakeList(list)),
                Err(e) => {
                    tracing::warn!(error = %e, "no host list for synchronous bake uploads");
                    return false;
                }
            }
        }
        let BakeList(list) = slot.as_ref().unwrap();
        let mut sync = BakeSync { publish: Vec::new(), keep: Vec::new() };
        // Restore the caller's thread-local even if recording unwinds.
        struct Baking(bool);
        impl Drop for Baking {
            fn drop(&mut self) { crate::texture::BAKING.set(self.0); }
        }
        let _baking = Baking(crate::texture::BAKING.replace(bake_exact()));
        self.flush_for_bake(list, host, Some(&mut sync));
        self.early_textures(list, false, true, Some(&mut sync));
        crate::texture::BAKING.set(bake_exact());
        self.bake_sources(list, p, began.elapsed().as_millis() as u64, Some(&mut sync));
        list.close();
        gpu.execute_sync_internal(list);
        list.reset();
        crate::fixes::BAKE_SYNC.add(1);
        for (index, handle, key) in sync.publish {
            if host.publish_uploaded_slot(index, handle, key) {
                crate::fixes::BAKE_PUBLISHED.add(1);
            }
        }
        host.texture_views_remade();
        host.texture_slots_flip();
        drop(sync.keep);
        true
    }

    fn is_bake_draw(&self, p: &HostPipeline) -> bool {
        // Adapted from edsuuu VI-BR-PORT 10ac68f9d: extend the existing
        // bake path (budgets, named slots and optional synchronous uploads).
        if p.stages.iter().any(|s| s.shader.bakes_by_name() || bake_shader_known(&s.shader.hash, false)) {
            return true;
        }
        if !crate::fixes::bake_detect_wide() {
            return false;
        }
        let wide = p.stages.iter().any(|s| bake_shader_known(&s.shader.hash, true)) || wide_bake_shape(self.depth, self.targets.len(), self.targets.first()
            .and_then(|&t| crate::resource::texture_kind(t as This)).map(|(w, h, _)| (w, h)));
        if wide { crate::fixes::BAKE_WIDE.add(1); }
        wide
    }

    /// Runs the pass that uploads textures picked by index
    /// ([`State::heap_textures`]) where nothing has asked for it yet
    /// ([`early_budgets`]): once a frame for a few milliseconds, at the
    /// frame's first draw with a view heap set, and with a larger budget
    /// of its own before every draw whose pixel shader is one of the
    /// title's bake programs. The uploads are recorded into `list` ahead
    /// of the draw being bound, as the world's pass records them.
    fn early_textures(&self, list: &HostList, compute: bool, is_bake: bool, sync: Option<&mut BakeSync>) {
        let (early_ms, bake_ms) = early_budgets();
        if compute || (early_ms == 0 && bake_ms == 0) {
            return;
        }
        let bake = bake_ms > 0 && is_bake;
        static FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
        // The milliseconds this frame's bake draws have taken so far: a
        // frame has several, and together they get `bake_ms`.
        static BAKED_MS: AtomicU64 = AtomicU64::new(0);
        let frame = crate::frame::current();
        let first = FRAME.swap(frame, Ordering::Relaxed) != frame;
        if first {
            BAKED_MS.store(0, Ordering::Relaxed);
        }
        let left = bake_ms.saturating_sub(BAKED_MS.load(Ordering::Relaxed));
        let budget = if bake && left > 0 {
            // What a bake may read must be there now: up to 2 GiB.
            (left, 2 << 30)
        } else if first && early_ms > 0 {
            (early_ms, 64 << 20)
        } else {
            return;
        };
        let Some(heap) = self
            .heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| !h.samplers())
        else {
            return;
        };
        let Some(host) = heap.host() else {
            return;
        };
        let bake = bake && left > 0;
        if bake && !first && bake_exact() {
            let (writes, noted) = host.texture_news();
            if !noted && BAKE_SERVED.load(Ordering::Relaxed) == writes + 1 {
                return;
            }
        }
        let n = EARLY_TEXTURE_PASSES[usize::from(bake)].fetch_add(1, Ordering::Relaxed) + 1;
        if bake && n.is_power_of_two() {
            let [slots, due, ..] = HEAP_TEXTURES_QUEUE.each_ref().map(|c| c.load(Ordering::Relaxed));
            tracing::info!(
                frame,
                bakes = n,
                queued_at_the_last_pass = slots,
                due_at_the_last_pass = due,
                uploaded_so_far = HEAP_TEXTURES.load(Ordering::Relaxed),
                "a draw of the title's decoration bake: textures picked by index are uploaded first (VICTORY_BAKE_TEXTURES_MS=0: not)"
            );
        }
        let began = std::time::Instant::now();
        PASS_BUDGET.set(Some((budget.0, budget.1, bake)));
        crate::texture::BAKING.set(bake && bake_exact());
        self.heap_textures(list, heap, host, sync);
        crate::texture::BAKING.set(false);
        PASS_BUDGET.set(None);
        if bake {
            BAKED_MS.fetch_add(began.elapsed().as_millis() as u64, Ordering::Relaxed);
        }
    }

    /// The view heap bound now and its host heap, if both are there.
    fn view_heap(&self) -> Option<(&crate::descriptor::Heap, &crate::descriptor::host::HostHeap)> {
        let heap = self
            .heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| !h.samplers())?;
        Some((heap, heap.host()?))
    }

    /// Before a draw of the decoration bake: every texture slot the bake's
    /// data names ([`bake_named_slots`]) whose host slot is not made from
    /// what the title has there now is made now, and its texture made
    /// readable as a table read would (a texture the title fills is
    /// uploaded; one the host writes is moved to a read state), except the
    /// draw's own targets. `VICTORY_BAKE_SLOTS=0`: only counted, as before.
    ///
    /// The bake picks its sources by index from the view heap, once per
    /// character: a slot the host heap does not show then is baked as
    /// nothing for the run. Such slots were found at 8 to 16 of the 19 to 26
    /// textures each bake draw names (bake probe, RTX 5070 Ti, Series X,
    /// with the heap sync off and on): texture objects the host writes, of
    /// which the bake's own five targets and nine 256x256 textures at one
    /// address. Their host slots wait for things that may come only at the
    /// submission (the heap sync, `descriptor::make_waiting`) or never (a
    /// record the title copied as bytes with the heap sync off, its default;
    /// a texture used by no table, whose host copy is never asked for).
    /// Made here, nothing is left to those.
    ///
    /// One line per bake draw (the first 64, then at each power of two):
    /// the textures named, those whose host slot was made here, those
    /// still without a host resource, those not all mapped, those the
    /// title fills whose memory reads zero at its start, middle and end,
    /// and the milliseconds the texture pass took before it.
    fn bake_sources(&self, list: &HostList, p: &HostPipeline, waited_ms: u64, mut sync: Option<&mut BakeSync>) {
        static DRAWS: AtomicU64 = AtomicU64::new(0);
        let Some((heap, host)) = self.view_heap() else {
            return;
        };
        let make = bake_slots_on();
        let buffers = self.bake_buffers(p);
        let slots = bake_named_slots(&buffers, BAKE_SLOTS_MOST, |v| {
            heap.handle(v)
                .and_then(crate::descriptor::view)
                .is_some_and(|view| crate::descriptor::host::is_texture_view(&view))
        });
        let mut c = BakeSources { named: slots.len() as u64, ..Default::default() };
        for slot in slots {
            let Some(handle) = heap.handle(slot) else { continue };
            let Some(view) = crate::descriptor::view(handle) else { continue };
            if let Some((address, bytes, fills)) = texture_span(&view) {
                let mapped = crate::texture::mapped_bytes(address as *const u8, bytes as usize);
                if mapped < bytes {
                    c.unmapped += 1;
                } else if fills && windows_with_data(address, bytes) == 0 {
                    c.empty += 1;
                }
            }
            let made = if let Some(sync) = sync.as_deref_mut() {
                self.bake_slot_sync(list, host, slot, handle, make, sync)
            } else {
                self.bake_slot(list, host, slot, handle, make)
            };
            match made {
                Some(true) => c.made += 1,
                Some(false) => c.no_host_slot += 1,
                None => {}
            }
        }
        let n = DRAWS.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 64 || n.is_power_of_two() {
            tracing::info!(
                bake = n,
                frame = crate::frame::current(),
                sources = c.named,
                made_now = c.made,
                no_host_slot = c.no_host_slot,
                not_all_mapped = c.unmapped,
                empty = c.empty,
                waited_ms,
                slots_made = make,
                "a draw of the decoration bake: the textures its data names (made now: their host slot was made before the draw; no_host_slot: still none; empty: the title fills it and its memory reads zero; VICTORY_BAKE_SLOTS=0: not made)"
            );
        }
    }

    fn bake_slot_sync(
        &self, list: &HostList, host: &crate::descriptor::host::HostHeap,
        slot: u32, handle: u64, make: bool, sync: &mut BakeSync,
    ) -> Option<bool> {
        if host.texture_slot_made_from(slot, handle) { return None; }
        if !make { return Some(false); }
        let (view, key) = host.prepare_bake_slot(slot, handle)?;
        let placed = crate::descriptor::host::placed_texture(&view);
        let resource = match placed.as_ref().unwrap_or(&view) {
            View::Shader(r, _) => *r as This,
            _ => return Some(false),
        };
        let copy = crate::resource::host_copy(resource)?;
        let own_target = self.targets.contains(&(resource as usize)) || self.depth == resource as usize;
        if !own_target {
            let was_staged = crate::texture::is_staged(resource);
            readable(list, ResourceType::Srv, &view);
            let first = match &view {
                View::Placed(_, _, desc) => crate::resource::first_mip(desc),
                _ => 0,
            };
            let ready = !crate::texture::title_written(&copy.texture)
                || crate::texture::is_staged(resource)
                || crate::texture::ahead::there(resource)
                || crate::texture::unchanged(resource, first);
            if !was_staged { crate::texture::unstage(resource); }
            if !ready { return Some(false); }
        }
        sync.keep.push(copy);
        sync.publish.push((slot, handle, key));
        Some(true)
    }

    /// One texture slot a bake names (`State::bake_sources`), at `handle`:
    /// `None` if its host slot shows a host resource made from the title's
    /// record already; otherwise (with `make`) made now, as a draw reading
    /// it would make it, its texture made readable unless it is one of the
    /// draw's targets or its depth texture, and whether it shows one now.
    fn bake_slot(
        &self,
        list: &HostList,
        host: &crate::descriptor::host::HostHeap,
        slot: u32,
        handle: u64,
        make: bool,
    ) -> Option<bool> {
        if host.texture_slot_made_from(slot, handle) {
            return None;
        }
        if make {
            let made = host.mirror(slot, handle, true);
            let own_target = match &made {
                Some(View::Shader(r, _)) => self.targets.contains(r) || (self.depth != 0 && *r == self.depth),
                _ => false,
            };
            if let Some(made) = made.as_ref().filter(|_| !own_target) {
                readable(list, ResourceType::Srv, made);
            }
        }
        Some(host.texture_slot_made_from(slot, handle))
    }

    /// The memory of the buffers this draw's tables name (constant buffers
    /// and buffer views), and of its root views, at most 16 KiB of each,
    /// then its root constants, each under a made-up address: where the
    /// decoration bake keeps the indices of the textures it picks.
    fn bake_buffers(&self, p: &HostPipeline) -> Vec<(u64, Vec<u8>)> {
        let mut buffers: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut take = |address: u64, len: u64| {
            if address == 0 || len == 0 || buffers.iter().any(|(a, _)| *a == address) {
                return;
            }
            let len = (len.min(16 << 10) as usize) & !3;
            let mut bytes = vec![0u8; len];
            crate::host::copy_mapped(bytes.as_mut_ptr(), address as *const u8, len, false);
            buffers.push((address, bytes));
        };
        let roots = self.roots_ref(false);
        for stage in &p.stages {
            let Some(translated) = stage.shader.translated() else { continue };
            for u in &translated.used {
                if let (RootType::Table, Some(Root::Table(table))) = (u.root, roots.get(usize::from(u.slot))) {
                    let handle = table + u64::from(u.table_offset_dwords) * 4;
                    match crate::descriptor::view(handle) {
                        Some(View::Constant(address, size)) => take(address, u64::from(size)),
                        Some(view) => {
                            if let Some((address, len)) = crate::descriptor::host::buffer_range(&view) {
                                take(address, len);
                            }
                        }
                        None => {}
                    }
                }
            }
        }
        for root in roots {
            if let Root::View(address) = root {
                take(*address, 4096);
            }
        }
        // The root constants have no address: a made-up one each.
        for (i, root) in roots.iter().enumerate() {
            if let Root::Constants(values) = root {
                let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
                buffers.push((u64::MAX - i as u64, bytes));
            }
        }
        buffers
    }

    /// The queue's side of the card accounting line
    /// (`crate::resource::card_accounting`, which says what the line
    /// holds): the slots that are due, by what their texture has on the
    /// card. Off unless `VICTORY_CARD_ACCOUNTING=1`; then at the first pass
    /// that finds the card without room, and every five seconds after it.
    /// Nothing is made, uploaded or counted as used here. For 18,000 due
    /// slots: 18,000 looks at a title slot and at the texture it views, a
    /// lock each, some milliseconds of the thread that records the frame.
    fn card_accounting(
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
        frame: u64,
        room: bool,
    ) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("VICTORY_CARD_ACCOUNTING").is_some_and(|v| v == "1")) {
            return;
        }
        // When the next line is due (0: none yet, the card has had room).
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let now = crate::host::now_ms().max(1);
        let next = NEXT.load(Ordering::Relaxed);
        // (With levels on demand the card may never be without room: the
        // lines then start with the first texture made that way.)
        let by_level = crate::tiles::STATS[4].load(Ordering::Relaxed) > 0;
        let due_now = if next == 0 { !room || by_level } else { now >= next };
        if !due_now || NEXT.compare_exchange(next, now + 5000, Ordering::Relaxed, Ordering::Relaxed).is_err() {
            return;
        }
        // Due slots; of them uploaded before; of them viewing nothing the
        // title fills; and the textures (each once) whose host copy is
        // alive, with their bytes on the card.
        let mut due = [0u64; 5];
        // Textures (each once) that never had a host copy, and ones whose
        // host copy was let go: where their memory is, and its bytes.
        let (mut never, mut gone) = (Vec::new(), Vec::new());
        let mut seen = std::collections::BTreeSet::new();
        for (index, uploaded) in host.texture_slots_all_due(frame) {
            due[0] += 1;
            due[1] += u64::from(uploaded);
            let state = match heap.handle(index).and_then(crate::descriptor::view) {
                Some(View::Placed(false, resource, desc)) if resource[0] != 1 => {
                    let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                    match crate::resource::placed_known(address, &resource) {
                        Some(texture) => crate::resource::copy_state(texture),
                        // No title texture was made for it: the pass never
                        // got as far as making one.
                        None => Some((0, crate::resource::placed_bytes(&resource).unwrap_or(0), address)),
                    }
                }
                Some(View::Shader(object, _)) if crate::resource::title_fills(object as This) => {
                    crate::resource::copy_state(object as This)
                }
                _ => None,
            };
            let Some((state, bytes, memory)) = state else {
                due[2] += 1;
                continue;
            };
            if !seen.insert(memory) {
                continue;
            }
            match state {
                2 => {
                    due[3] += 1;
                    due[4] += bytes;
                }
                1 => gone.push((memory, bytes)),
                _ => never.push((memory, bytes)),
            }
        }
        crate::resource::card_accounting(room, due, never, gone);
    }

    /// The texture side of [`State::heap_buffers`]: textures the title fills
    /// itself (streamed pages, layout-library copies) whose views sit in the
    /// view heap are created (placed textures have no host texture until
    /// something reads them) and uploaded, as a table read would do, for
    /// shaders that pick them by a computed index. Within a budget of bytes
    /// per frame and in all; the rest waits for later lists and frames.
    /// The most recently written slots first (`TextureQueue::due`); slots
    /// draws read through tables are not in the queue.
    /// shortcut: uploaded once, and again only when the title rewrites the
    /// slot. A placed texture not all mapped yet is uploaded with what is
    /// there and looked at again (1, 2, 4, ... frames later, at most about
    /// a second): uploaded again when more of it is mapped. Pages mapped
    /// in place of others, and contents changed with no descriptor write,
    /// are missed (hook the page-mapping events for those).
    /// `VICTORY_HEAP_TEXTURES=0` turns it off.
    fn heap_textures(
        &self,
        list: &HostList,
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
        sync: Option<&mut BakeSync>,
    ) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("VICTORY_HEAP_TEXTURES").is_none_or(|v| v != "0")) {
            return;
        }
        let called = std::time::Instant::now();
        HEAP_TEX[TEX_CALLS].fetch_add(1, Ordering::Relaxed);
        self.heap_textures_timed(list, heap, host, sync);
        HEAP_TEX[TEX_US].fetch_add(called.elapsed().as_micros() as u64, Ordering::Relaxed);
    }

    /// [`State::heap_textures`], timed by it.
    fn heap_textures_timed(
        &self,
        list: &HostList,
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
        mut sync: Option<&mut BakeSync>,
    ) {
        let lean = heap_tex_lean();
        let memory = crate::host::host().and_then(|h| h.video_memory());
        // `VICTORY_TEXTURE_STAGE_MB` sets it: a backlog of tens of thousands of
        // textures (a scene's first minutes) then drains in fewer frames.
        static PER_FRAME_MB: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
        let asked = *PER_FRAME_MB.get_or_init(|| {
            std::env::var("VICTORY_TEXTURE_STAGE_MB").ok().and_then(|v| v.trim().parse::<u64>().ok())
        });
        let per_frame = match asked {
            Some(mb) => mb << 20,
            None => staging_budget_per_frame(memory.map(|[budget, ..]| budget)),
        };
        static FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
        static SPENT: AtomicU64 = AtomicU64::new(0);
        let frame = crate::frame::current();
        if FRAME.swap(frame, Ordering::Relaxed) != frame {
            SPENT.store(0, Ordering::Relaxed);
        }
        // No more of them are made while the card has no room
        // (`resource::room`): by what is alive now, not by what was ever
        // staged (4 GB in all, after which later textures stayed empty for
        // the run). The ones nothing names any more are let go, which
        // makes room again: so the slots are still looked at (the pass
        // returned here, and a slot whose texture had been streamed out
        // kept its host copy for as long as the card was full).
        let mut room = crate::resource::room(memory);
        // Bytes uploaded by this pass since the card was last asked
        // whether it has room: asked again every 32 MiB (a pass may upload
        // 192 MB and more, and one asking a pass let the queue run some
        // 400 MB past its line while the world loaded: run 193).
        let mut since_asked = 0u64;
        if !room {
            HEAP_TEXTURES_FULL.fetch_add(1, Ordering::Relaxed);
            once!("textures picked by index: the card has no room for more; they wait");
        }
        let mut refused = 0;
        // Room again: the slots held back while the card was full are due
        // now (`full_card_pass`).
        if room {
            host.texture_slots_room(frame);
        }
        // Slots whose texture's memory the runtime mapped, unmapped or
        // wrote since the last pass are due again.
        host.texture_slots_remapped(frame);
        host.texture_slots_short(frame);
        // The slots of textures whose first level with memory (levels on
        // demand), or whose host copy for one with more levels, changed since
        // the last pass are made again from it; those whose new view's upload
        // has run are made from that.
        host.texture_views_remade();
        host.texture_slots_flip();
        // And with room, the textures whose upload left a held level
        // without the card's memory are uploaded again.
        if room {
            host.texture_slots_waiting(frame);
        }
        let baking = crate::texture::BAKING.get();
        let (mut due, census) = host.texture_slots_due(frame, if baking { 1 << 16 } else { 4096 });
        // (Those that are due later after all that are due.)
        let on_time = due.len();
        if baking {
            let known: std::collections::HashSet<u32> = due.iter().map(|&(index, _)| index).collect();
            static AHEAD: AtomicU64 = AtomicU64::new(u64::MAX);
            let again = AHEAD.swap(frame, Ordering::Relaxed) == frame;
            let (ahead, _) = host.texture_slots_due(frame + BAKE_AHEAD[usize::from(again)], 1 << 16);
            due.extend(ahead.into_iter().filter(|(index, _)| !known.contains(index)));
        }
        HEAP_TEXTURES_WAITING.store(census[0], Ordering::Relaxed);
        for (count, now) in HEAP_TEXTURES_QUEUE.iter().zip(census) {
            count.store(now, Ordering::Relaxed);
        }
        // Where the card's memory is, and what the due slots would need
        // (`VICTORY_CARD_ACCOUNTING=1`; a line when the card first has no
        // room, and every five seconds after it).
        Self::card_accounting(heap, host, frame, room);
        // The frames in about four seconds, between 16 and 256: how long a
        // slot with nothing to upload waits at most for its next look. In
        // frames alone it was 120: four minutes at the opening cutscene's
        // half a frame per second, while the title streams by the clock.
        // (About a second before the runtime told of the memory it maps:
        // the looks are now only for what that does not tell.)
        static PASSED: AtomicU64 = AtomicU64::new(0);
        let now = crate::host::now_ms();
        let took = now.saturating_sub(PASSED.swap(now, Ordering::Relaxed)).max(1);
        let most = (4000 / took).clamp(16, 256);
        // What a table entry of a texture a shader samples says.
        let sampled = UsedResource {
            kind: ResourceType::Srv,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 8,
            user_data: 0,
            slot: 0,
        };
        // Also within a time per pass: the pass runs on a thread that
        // records the frame, and making and staging 192 MB of textures took
        // 1.6-2.2 s of each of the world's first twenty frames (run 20).
        // The rest waits for the next frames, as it does past the bytes.
        static SPAN_MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let span = std::time::Duration::from_millis(*SPAN_MS.get_or_init(|| {
            std::env::var("VICTORY_TEXTURE_STAGE_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(250)
        }));
        // A backlog (a scene's first minutes: 22,000 slots due, 2-3 minutes of black
        // surfaces at 192 MB a frame) gets three times the bytes and the time until it
        // drains; `VICTORY_TEXTURE_CATCHUP=0` keeps the plain budget.
        static CATCHUP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let catchup = *CATCHUP.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_CATCHUP").is_none_or(|v| v != "0"));
        let (per_frame, span) = if catchup && on_time >= 1024 { (per_frame * 3, span * 3) } else { (per_frame, span) };
        // A run made early (`State::early_textures`) has a budget of its
        // own: its bytes on top of what the frame has spent so far.
        // (Not `most`: that is the longest wait between looks, used below.)
        let (span, bytes_at_most, bake) = match PASS_BUDGET.get() {
            Some((ms, bytes, bake)) => {
                (std::time::Duration::from_millis(ms), SPENT.load(Ordering::Relaxed).saturating_add(bytes), bake)
            }
            None => (span, per_frame, false),
        };
        // `VICTORY_HEAP_TEX_LEAN` (next 452e3af0): one time budget a frame
        // for the loop of every caller but a bake's (what a bake reads must
        // be there), so a backlog is caught up over frames, not in runs of
        // 250-750 ms on the recording thread. A slot not reached keeps what
        // its host slot shows (the texture's last upload, or for one never
        // made a null view) until a later frame.
        static LEAN_SPENT: AtomicU64 = AtomicU64::new(0);
        let framed = lean && !bake && !baking;
        let span = if framed {
            let (usual, catching_up_ms) = heap_tex_ms();
            let budget_ms = if catchup && on_time >= 1024 { catching_up_ms } else { usual };
            span.min(heap_tex_left(&LEAN_SPENT, frame, budget_ms))
        } else {
            span
        };
        let began = std::time::Instant::now();
        BAKE_SERVED.store(0, Ordering::Relaxed);
        let mut served = true;
        for (index, write) in due {
            if SPENT.load(Ordering::Relaxed) >= bytes_at_most || began.elapsed() > span {
                served = false;
                if framed && began.elapsed() > span {
                    HEAP_TEX[TEX_CUT].fetch_add(1, Ordering::Relaxed);
                }
                break;
            }
            // A placed texture whose memory is not mapped (not streamed in
            // yet, or streamed out again: the heap keeps tens of thousands
            // of such views) gets no host texture; looked at again soon (a
            // title writes a texture's view before its pages are mapped,
            // and the pass runs early in a frame). One of which some is
            // mapped (a texture streaming in: its smaller mips lie at the
            // start of its memory and arrive first) is uploaded with what
            // is there, and again when more is. (It was uploaded again
            // every 120 frames, changed or not; and asked by its first
            // page alone, one whose first page is the one missing counted
            // as not there.)
            // A slot uploaded whole is looked at again a few times
            // (`RECHECK_FRAMES`): the title writes a texture's view, and
            // may fill the texture's memory itself only afterwards, with
            // no descriptor write and nothing from the runtime to tell of
            // it. The host copy then kept what the memory held at the
            // first look for the rest of the run. The look reads 48 KiB;
            // only a changed texture is uploaded again.
            // `VICTORY_HEAP_RECHECK=0`: uploaded once, as before.
            // One found changed by such a look is looked at in the next frame
            // again: the textures left that change unnoticed are ones the
            // title paints all the time through another view of their pages
            // (all their blocks are shown at other addresses too), and each
            // was shown four frames late, over and over.
            // `VICTORY_HEAP_TEX_LEAN`: a slot uploaded with an asking is
            // looked at by write-watch or the guards ([`heap_tex_differs`]),
            // with no read of its memory.
            let mut again_in = RECHECK_FRAMES[0];
            if let Some(look) = host.texture_slot_checked(index) {
                let (at, len, looks, uploaded) = (look.at.0, look.at.1, look.looks, look.uploaded);
                let looking = std::time::Instant::now();
                let differs = heap_tex_differs(&look);
                HEAP_TEX[TEX_LOOKS].fetch_add(1, Ordering::Relaxed);
                HEAP_TEX[TEX_LOOK_US].fetch_add(looking.elapsed().as_micros() as u64, Ordering::Relaxed);
                if !differs {
                    HEAP_TEXTURES_RECHECKED[0].fetch_add(1, Ordering::Relaxed);
                    match RECHECK_FRAMES.get(usize::from(looks) + 1) {
                        // (The asking stays the upload's: any write since.)
                        Some(wait) => host.texture_slot_recheck(
                            index,
                            write,
                            frame + wait,
                            crate::descriptor::host::Relook { looks: looks + 1, ..look },
                        ),
                        None => host.texture_slot_done(index, write, None),
                    }
                    continue;
                }
                HEAP_TEX[TEX_CHANGED].fetch_add(1, Ordering::Relaxed);
                if recheck_soon() {
                    again_in = 1;
                }
                let n = HEAP_TEXTURES_RECHECKED[1].fetch_add(1, Ordering::Relaxed);
                if n < 200 || n.is_multiple_of(1000) {
                    // Whether its pages are the title's at other addresses
                    // too: what is written there is told of there alone.
                    let elsewhere = crate::inplace::shown_elsewhere(at as usize & !0xffff, (at + len) as usize);
                    let first = heap.handle(index).and_then(crate::descriptor::view).map_or(0, |view| match view {
                        View::Placed(false, _, desc) => crate::resource::first_mip(&desc),
                        _ => 0,
                    });
                    tracing::warn!(
                        first_level = first,
                        blocks_shown_elsewhere = elsewhere.len(),
                        slot = index,
                        address = format_args!("{at:#x}"),
                        bytes = len,
                        frames_after_upload = frame.saturating_sub(uploaded),
                        looks,
                        changed = n + 1,
                        "a texture picked by index changed after its upload with nothing to tell of it: uploaded again"
                    );
                }
            }
            let mut partly = None;
            let mut there = None;
            if let Some(View::Placed(false, resource, desc)) = heap.handle(index).and_then(crate::descriptor::view) {
                let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                let first = crate::resource::first_mip(&desc);
                let len = crate::resource::placed_bytes_from(&resource, first).unwrap_or(1);
                let part = TexPart::new(0);
                let mapped = crate::texture::mapped_bytes(address as *const u8, len as usize);
                drop(part);
                if mapped == 0 {
                    HEAP_TEXTURES_AWAY.fetch_add(1, Ordering::Relaxed);
                    // Streamed out: what the slot showed is let go.
                    host.texture_slot_gone(index);
                    host.texture_slot_later(index, write, frame, most);
                    continue;
                }
                host.texture_slot_here(index);
                there = Some(mapped);
                if mapped < len {
                    if mapped <= host.texture_slot_mapped(index) {
                        HEAP_TEXTURES_PARTLY[0].fetch_add(1, Ordering::Relaxed);
                        host.texture_slot_later(index, write, frame, most);
                        continue;
                    }
                    if !crate::texture::committed(address as *const u8, 1) {
                        HEAP_TEXTURES_PARTLY[2].fetch_add(1, Ordering::Relaxed);
                    }
                    partly = Some(mapped);
                }
            }
            // A texture object the host renders to or writes holds the
            // host's own contents: nothing to bring up to date, and this
            // pass is no use of it (its host copy is made when something
            // uses it, and its slots then: `descriptor::make_waiting`).
            if let Some(View::Shader(object, _)) = heap.handle(index).and_then(crate::descriptor::view)
                && crate::resource::buffer_bytes(object as This).is_none()
                && !crate::resource::title_fills(object as This)
            {
                host.texture_slot_done(index, write, None);
                continue;
            }
            // From here on a host texture is made: not without room. The
            // slot stays due.
            // Not so a slot already made from this very view: its host
            // texture exists, and uploading it again takes none of the
            // card's memory. It was refused all the same, so a texture the
            // title filled after its first upload kept its empty host copy
            // from the moment the card reached the line, which is the first
            // world frame in eight launches of nine: the same slots were
            // found changed again at every pass and never uploaded (run
            // 179: 33,000 such findings), and the main character's face
            // had its colour only in the launches that entered the world
            // under the line. `VICTORY_REUPLOAD_WHEN_FULL=0`: refused, as
            // before.
            let (mut short, mut reupload) = (false, false);
            if !room {
                let has_its_texture = reupload_when_full()
                    && heap.handle(index).is_some_and(|handle| host.texture_slot_made_from(index, handle));
                // Not whole, then: without its largest mips, up to a higher
                // line ([`crate::resource::ShortOfRoom`]).
                // Bake passes keep their existing whole-texture path.
                short = !has_its_texture && !bake && !baking && crate::resource::room_for_short();
                if !has_its_texture && !short {
                    refused += 1;
                    HEAP_TEXTURES_REFUSED.fetch_add(1, Ordering::Relaxed);
                    if full_card_pass() {
                        // Held back for the frames of about four seconds
                        // (`most`), or until the card has room; the pass
                        // goes on, within a count that bounds one pass.
                        host.texture_slot_held(index, write, frame + most);
                        if refused > 1024 {
                            break;
                        }
                    } else if refused > 256 {
                        break;
                    }
                    continue;
                }
                if short {
                    HEAP_TEXTURES_SHORT.fetch_add(1, Ordering::Relaxed);
                }
                reupload = has_its_texture;
            }
            // For the rest of this slot's turn: a host copy made here is
            // made without its largest mips.
            let _short = short.then(crate::resource::ShortOfRoom::begin);
            if reupload {
                let n = HEAP_TEXTURES_REUPLOADED_FULL.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 1 || n.is_multiple_of(500) {
                    tracing::info!(
                        so_far = n,
                        slot = index,
                        "a texture already on the card is brought up to date although the card has no room for new ones"
                    );
                }
            }
            // A slot that shows the texture by an earlier view of it (one
            // from another level) goes on doing so until the upload of what
            // the new one shows has run.
            let sync_bake = sync.is_some();
            let shows_other = !baking
                && !sync_bake
                && crate::resource::held_only()
                && heap.handle(index).is_some_and(|handle| host.texture_slot_shows_other(index, handle));
            // A slot that shows nothing of it yet, or something else, shows it
            // when the upload has run too.
            let late = !shows_other
                && !sync_bake
                && !baking
                && crate::descriptor::host::show_after()
                && heap.handle(index).is_some_and(|handle| !host.texture_slot_made_from(index, handle));
            let part = TexPart::new(1);
            let (view, upload_key) = if sync_bake || ((shows_other || late) && crate::fixes::texture_flip_record()) {
                match heap.handle(index).and_then(|handle| host.prepare_texture_slot(index, handle)) {
                    Some((view, key)) => {
                        crate::fixes::UPLOAD_KEYS.add(1);
                        (Some(view), Some(key))
                    }
                    None => (None, None),
                }
            } else {
                let view = heap.handle(index).and_then(|handle| {
                    if shows_other || late { crate::descriptor::view(handle) } else { host.mirror(index, handle, true) }
                });
                (view, None)
            };
            drop(part);
            let at_once = || {
                if !sync_bake && late && let Some(handle) = heap.handle(index) {
                    let _ = host.mirror(index, handle, true);
                }
            };
            let placed = view.as_ref().and_then(crate::descriptor::host::placed_texture);
            let resource = match placed.as_ref().or(view.as_ref()) {
                Some(&View::Shader(resource, _)) => resource as This,
                _ => {
                    at_once();
                    host.texture_slot_done(index, write, None);
                    continue;
                }
            };
            let texture = crate::resource::host_resource(resource);
            let title_fills = texture.is_some_and(crate::texture::title_written);
            if !title_fills {
                at_once();
                // a render target, a depth or unordered access texture: the host's own
                host.texture_slot_done(index, write, None);
                continue;
            }
            // A texture that has a staging buffer now is one draws read
            // through a table: they upload it, and check it at every
            // submission that samples it.
            let tabled = crate::texture::is_staged(resource);
            // The host copy holds these very bytes: nothing to upload.
            let first = match (&placed, &view) {
                (Some(_), Some(View::Placed(_, _, desc))) => crate::resource::first_mip(desc),
                _ => 0,
            };
            // `VICTORY_HEAP_TEX_LEAN`: the asking the later looks compare
            // with, made before the memory is read below (by the look at
            // whether the host copy holds it, or by the upload), for a
            // slot that will be looked at again: (address, bytes, asking).
            let pre = (lean && !tabled && partly.is_none() && heap_recheck())
                .then(|| crate::texture::title_span(resource, first))
                .flatten()
                .map(|(at, len)| (at, len, heap_tex_ask(at, len)));
            let part = TexPart::new(2);
            let same = !tabled && crate::texture::unchanged(resource, first);
            drop(part);
            if same {
                HEAP_TEXTURES_SAME.fetch_add(1, Ordering::Relaxed);
                if let (Some(sync), Some(key), Some(handle)) = (sync.as_deref_mut(), upload_key, heap.handle(index)) {
                    if let Some(copy) = crate::resource::host_copy(resource) { sync.keep.push(copy); }
                    sync.publish.push((index, handle, key));
                } else {
                    if shows_other && let Some(handle) = heap.handle(index) {
                        let _ = host.mirror(index, handle, true);
                    }
                    // Its bytes are in, or on the way there in a list before.
                    if late && texture.is_some_and(crate::pool::fresh) && !crate::texture::ahead::there(resource) {
                        if let Some(handle) = heap.handle(index) {
                            host.texture_slot_show_after(list, index, handle, upload_key);
                        }
                    } else {
                        at_once();
                    }
                }
                let again = partly.map(|mapped| (frame + 1, mapped));
                let memory = if again.is_none() && heap_recheck() { crate::texture::title_span(resource, first) } else { None };
                match memory {
                    Some(at) => {
                        host.texture_slot_recheck(index, write, frame + again_in, heap_tex_note(at, pre, 0, frame));
                    }
                    None => host.texture_slot_done(index, write, again),
                }
                continue;
            }
            // The first upload of a texture no list has used: on a queue of
            // its own, and the slot shows it as soon as that has run.
            let ahead = if late && !tabled && texture.is_some_and(crate::pool::fresh) {
                crate::texture::ahead::take(resource, first, there.filter(|_| partly.is_none()).unwrap_or(u64::MAX))
            } else {
                None
            };
            if let Some(ahead) = &ahead {
                use crate::texture::ahead::Taken;
                let (Taken::New(job) | Taken::Known(job)) = ahead;
                if let Some(handle) = heap.handle(index) {
                    host.texture_slot_show_ahead(job, index, handle, upload_key);
                }
                if let Taken::New(job) = ahead {
                    crate::texture::ahead::send(job);
                }
            }
            let late = late && ahead.is_none();
            if let Some(view) = &view
                && ahead.is_none()
            {
                // (What was found mapped of it a moment ago is not asked
                // again, unless the host copy may need more.)
                crate::texture::PICKING.set(Some(there.filter(|_| partly.is_none()).unwrap_or(u64::MAX)));
                let _part = TexPart::new(3);
                readable(list, sampled.kind, view);
                crate::texture::PICKING.set(None);
            }
            if let (Some(sync), Some(key), Some(handle)) = (sync.as_deref_mut(), upload_key, heap.handle(index)) {
                // No staging means the upload could not be recorded; keep the slot due.
                if !crate::texture::is_staged(resource) {
                    served = false;
                    break;
                }
                if let Some(copy) = crate::resource::host_copy(resource) { sync.keep.push(copy); }
                sync.publish.push((index, handle, key));
            }
            if shows_other && let Some(handle) = heap.handle(index) {
                host.texture_slot_flip(list, index, handle, upload_key);
            }
            if late && let Some(handle) = heap.handle(index) {
                host.texture_slot_show_after(list, index, handle, upload_key);
            }
            #[cfg(feature = "diagnostics")]
            if crate::book::on()
                && let Some(texture) = texture.filter(|t| crate::pool::fresh(t))
            {
                use windows::core::Interface;
                let raw = texture.as_raw() as usize;
                let asked = crate::host::submissions();
                list.defer_host(move || {
                    let (started, finished) = crate::host::submissions();
                    crate::book::note(raw, || {
                        format!(
                            "; upload for slot {index} recorded at submissions {asked:?}, sent as submission {started} (finished {finished}) at {:.3} s",
                            crate::host::now_ms() as f64 / 1e3
                        )
                    });
                });
            }
            // A texture view the host refuses removes the device: name it.
            static GONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !GONE.load(Ordering::Relaxed)
                && let Some(why) = crate::descriptor::host::device_removed()
            {
                GONE.store(true, Ordering::Relaxed);
                let text: String = format!("{view:?}").chars().take(300).collect();
                tracing::error!(why, slot = index, "the host device went while textures picked by index were made ready; last: {text}");
                crate::host::log_removal_context();
                return;
            }
            let (bytes, whole) = crate::texture::staged(resource, there.is_none()).unwrap_or((0, true));
            // Not all of it there: looked at again next frame, and from
            // then on as a slot with nothing new (a placed texture: until
            // more of it is mapped; a texture object at an address the
            // title mapped: again in 120 frames, as before).
            let again = match partly {
                Some(mapped) => Some((frame + 1, mapped)),
                None => (!whole).then_some((frame + 120, 0)),
            };
            if again.is_some() {
                HEAP_TEXTURES_PARTLY[1].fetch_add(1, Ordering::Relaxed);
            }
            if tabled {
                // Nothing was staged here, so nothing is counted or spent,
                // and the staging buffer stays: taking it away made the
                // next draw that reads the texture through a table stage,
                // detile and upload all of it once more.
                HEAP_TEXTURES_TABLED.fetch_add(1, Ordering::Relaxed);
                host.texture_slot_done(index, write, again);
                continue;
            }
            // Uploaded: the list holds the staging buffer until it has run;
            // a table read, or the next look at a texture not all mapped
            // yet, makes it anew. (Kept for those until now: every partly
            // streamed texture of the heap held a staging buffer of its full
            // size for good.)
            let memory = if again.is_none() && heap_recheck() {
                crate::texture::staged_memory(resource)
            } else {
                None
            };
            crate::texture::unstage(resource);
            SPENT.fetch_add(bytes, Ordering::Relaxed);
            since_asked += bytes;
            if room && since_asked >= 32 << 20 {
                since_asked = 0;
                room = crate::resource::room(crate::host::host().and_then(|h| h.video_memory()));
            }
            HEAP_TEXTURE_BYTES.fetch_add(bytes, Ordering::Relaxed);
            HEAP_TEXTURES.fetch_add(1, Ordering::Relaxed);
            match memory {
                // Whole and uploaded: looked at again (see above); with
                // `VICTORY_HEAP_TEX_LEAN` by the asking made before the
                // upload read the memory, if it covers what was read.
                Some(at) => {
                    host.texture_slot_recheck(index, write, frame + again_in, heap_tex_note(at, pre, 0, frame));
                }
                None => host.texture_slot_done(index, write, again),
            }
        }
        if framed {
            heap_tex_spend(&LEAN_SPENT, frame, began.elapsed().as_micros() as u64);
        }
        if baking && served {
            BAKE_SERVED.store(host.texture_news().0 + 1, Ordering::Relaxed);
        }
    }

    /// For the frame listing, after a dropped dispatch's line: its group
    /// counts and the compute root arguments it was recorded with (root
    /// constants as hex dwords, root views with the title buffer they
    /// point into). A program that does not translate has no bindings to
    /// list; these say which memory it would have read and written (the
    /// ray-tracing structure builder passes its buffers this way).
    #[cfg(feature = "diagnostics")]
    fn list_dropped_roots(&self, groups: [u32; 3]) {
        crate::capture::op(0, || {
            use std::fmt::Write;
            let [x, y, z] = groups;
            let mut text = format!("  its roots ({x}x{y}x{z}):");
            for (slot, root) in self.compute.iter().enumerate() {
                match root {
                    Root::None => {}
                    Root::Table(a) => {
                        let _ = write!(text, " {slot}=table {a:#x}");
                    }
                    Root::Constants(v) => {
                        let _ = write!(text, " {slot}=constants {:x?}", &v[..v.len().min(48)]);
                    }
                    Root::View(a) => {
                        let _ = write!(text, " {slot}=view {a:#x}");
                        match crate::shadow::extent(*a) {
                            Some((start, len)) => {
                                let _ = write!(text, " in buffer {start:#x}+{len:#x}");
                            }
                            None => text.push_str(" in no buffer"),
                        }
                    }
                }
            }
            text
        });
    }

    /// `VICTORY_HIT_DROP_LOG=1`: the first dropped dispatch of each
    /// hit-shading or structure-builder program, with how it was
    /// dispatched (`how`), the views its native code reads and writes and
    /// the root views it was given (`crate::hit_fallback`).
    #[cfg(feature = "diagnostics")]
    fn log_hit_drop(&self, how: impl FnOnce() -> String) {
        use std::fmt::Write;
        if !crate::hit_fallback::drop_log() {
            return;
        }
        let this = self.pipeline as This;
        let builder = crate::pipeline::is_builder(this);
        let Some(shader) = crate::pipeline::shaders_of(this).iter().find(|s| s.shades_hits || builder) else {
            return;
        };
        if !crate::hit_fallback::first_drop(&shader.hash) {
            return;
        }
        let mut text = String::new();
        for program in shader.programs().unwrap_or_default() {
            for u in program.used.iter().filter(|u| matches!(u.kind, ResourceType::Uav | ResourceType::Srv)) {
                let what = match (u.root, self.compute.get(usize::from(u.slot))) {
                    (RootType::Table, Some(Root::Table(table))) => {
                        describe(crate::descriptor::view(table + u64::from(u.table_offset_dwords) * 4).as_ref())
                    }
                    (_, Some(Root::View(address))) => match crate::shadow::extent(*address) {
                        Some((start, len)) => format!("root view {address:#x} in buffer {start:#x}+{len:#x}"),
                        None => format!("root view {address:#x} in no buffer"),
                    },
                    (root, _) => format!("{root:?}, nothing bound"),
                };
                let _ = write!(text, "\n    {:?} s{}+{}: {what}", u.kind, u.slot, u.table_offset_dwords);
            }
        }
        for (slot, root) in self.compute.iter().enumerate() {
            match root {
                Root::View(address) => {
                    let _ = write!(text, "\n    root {slot}: view {address:#x}");
                    if let Some((start, len)) = crate::shadow::extent(*address) {
                        let _ = write!(text, " in buffer {start:#x}+{len:#x}");
                    }
                }
                Root::Constants(v) => {
                    let _ = write!(text, "\n    root {slot}: constants {:x?}", &v[..v.len().min(16)]);
                }
                Root::Table(_) | Root::None => {}
            }
        }
        tracing::info!(
            hash = %shader.hash,
            program = if builder { "structure builder" } else { "hit shading" },
            "dropped dispatch (VICTORY_HIT_DROP_LOG): {}{text}",
            how()
        );
    }

    #[cfg(feature = "diagnostics")]
    pub(crate) fn census(&self, command: crate::draw_census::Command) -> Option<crate::draw_census::Attempt> {
        crate::draw_census::on().then(|| crate::draw_census::Attempt::new(crate::draw_census::Key::new(
            command, crate::pipeline::census_kind(self.pipeline as This), self.census_targets,
        )))
    }

    /// Runs a dispatch on the host.
    pub(crate) fn dispatch(&mut self, list: &HostList, x: u32, y: u32, z: u32, flags: u32) {
        #[cfg(feature = "diagnostics")]
        let mut census = self.census(crate::draw_census::Command::Compute);
        // It may write the arguments a window holds clamped.
        self.window = None;
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            crate::pipeline::note_drop(self.pipeline as This);
            return;
        }
        // From edsuuu VI-BR-PORT ab4571df0: omit before bind registers any
        // refresh, writer or pending copy-back (including the whole-heap UAV).
        if crate::pipeline::skips_ray_only(self.pipeline as This) {
            return;
        }
        // The ray-tracing structure builder's stages run all or none.
        if crate::pipeline::is_builder(self.pipeline as This) && !crate::pipeline::builder_runs() {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            {
                crate::pipeline::note_why("a stage of the ray-tracing structure builder, which is off".to_owned());
                self.list_dropped_roots([x, y, z]);
                self.log_hit_drop(|| format!("direct {x}x{y}x{z} groups"));
            }
            return;
        }
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            #[cfg(feature = "diagnostics")]
            if let Some(c) = &mut census { c.no_pipeline = true; }
            once!(
                pipeline = format_args!("{:#x}", self.pipeline),
                "a dispatch without a host pipeline dropped"
            );
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            {
                crate::pipeline::note_drop(self.pipeline as This);
                self.list_dropped_roots([x, y, z]);
                self.log_hit_drop(|| format!("direct {x}x{y}x{z} groups"));
            }
            return;
        };
        if !p.compute {
            once!("a dispatch with a graphics pipeline");
            return;
        }
        // Decide from the plain translation before bind fetches the host words.
        // fxceless/victory-fork #994 (PiloteCode), f90061d6, alongside the existing X-only prologue.
        let size = (flags & THREAD_DIMENSIONS != 0 && thread_dimensions())
            .then(|| p.stages.first().and_then(|s| s.translated().threads))
            .flatten();
        let threads = [x, y, z];
        let [x, y, z] = size.map_or(threads, |size| dispatch_groups(threads, size));
        let limited = size.is_some_and(|size| cut_short(threads, size))
            && compute_word(p, victory_shader::emit::USER_DISPATCH_THREADS_X).is_none()
            && thread_limits_on()
            // (only with the builder on: nothing changes with it off)
            && crate::pipeline::builder_wanted();
        let p = if limited {
            match crate::pipeline::thread_limited_pipeline(self.pipeline as This) {
                Some(limited) => {
                    self.limits = Some(threads);
                    limited
                }
                None if crate::pipeline::is_builder(self.pipeline as This) => {
                    crate::pipeline::builder_off(
                        "a stage dispatched by thread counts has no form that runs only those threads",
                    );
                    DROPPED.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                None => {
                    once!(pipeline = p.name, "no thread-limited form: the dispatch's cut-short groups run whole");
                    p
                }
            }
        } else {
            p
        };
        if !self.bind(list, p, true) {
            self.limits = None;
            DROPPED.fetch_add(1, Ordering::Relaxed);
            // A stage of the structure builder that cannot be bound is a
            // dropped stage: the others stop too.
            if crate::pipeline::is_builder(self.pipeline as This) {
                crate::pipeline::builder_rests("one of its dispatches could not be bound");
            }
            return;
        }
        #[cfg(feature = "diagnostics")]
        let counts = size.map_or_else(String::new, |_| {
            let [a, b, c] = threads;
            format!(" threads {a}x{b}x{c}")
        });
        #[cfg(feature = "diagnostics")]
        list.note_op(|| self.op_text(format!("dispatch {x}x{y}x{z}{counts}"), true));
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_builder(self.pipeline as This) {
            crate::capture::op(list as *const _ as usize, || format!("builder {}", p.name));
            self.list_dropped_roots([x, y, z]);
        }
        // Counted in threads: whole groups of them, and the program is told
        // how many of the last one run, where it asks (its `bind` set that to
        // all of them).
        if size.is_some() {
            if !crate::pipeline::is_builder(self.pipeline as This) {
                once!(pipeline = p.name, "a dispatch counted in threads that is not the structure builder's");
            }
            if let Some((param, word)) = compute_word(p, victory_shader::emit::USER_DISPATCH_THREADS_X) {
                // SAFETY: an open list; the root signature has the word.
                unsafe { list.list.SetComputeRoot32BitConstant(param, threads[0], word) };
            }
        }
        // SAFETY: an open list with everything set.
        unsafe { list.list.Dispatch(x, y, z) };
        #[cfg(feature = "diagnostics")]
        if let Some(c) = &mut census { c.submitted = true; }
        self.limits = None;
        self.buffers_written();
        DISPATCHED.fetch_add(1, Ordering::Relaxed);
        if let Some(role) = p.stages.first().and_then(|s| s.shader.ambient)
            && crate::ambient::on()
            && crate::ambient::wanted(role)
        {
            let recorded = self.ambient(list, p, role);
            if recorded != crate::ambient::Recorded::Nothing {
                self.host_pipeline = 0;
                self.host_roots[1] = 0;
            }
            if recorded == crate::ambient::Recorded::Heaps {
                // Set again at the next bind (no title heap is this).
                self.host_heaps = [usize::MAX; 2];
            }
        }
    }

    /// The stand-in for the indirect light after a dispatch of `p`
    /// (`crate::ambient`). Whether it recorded anything.
    fn ambient(&self, list: &HostList, p: &HostPipeline, role: crate::ambient::Role) -> crate::ambient::Recorded {
        use crate::ambient::{AIR, DEPTH, LIGHT, RADIANCE, REFLECTIONS, Recorded, Role, Views};
        let Some(t) = p.stages.first().map(|s| s.translated()) else {
            return Recorded::Nothing;
        };
        let Some(heap) = (self.heaps[0] != 0).then(|| crate::descriptor::heap(self.heaps[0] as This).host()).flatten()
        else {
            return Recorded::Nothing;
        };
        let entry = |kind: ResourceType, (slot, offset): (u8, u32)| {
            t.used.iter().find(|u| {
                u.kind == kind && u.root == RootType::Table && (u.slot, u.table_offset_dwords) == (slot, offset)
            })?;
            let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(slot)) else {
                return None;
            };
            let resource = match (kind, crate::descriptor::view(table + u64::from(offset) * 4)?) {
                (ResourceType::Srv, View::Shader(r, _))
                | (ResourceType::Uav, View::Unordered(r, ..)) => r,
                (_, View::Shader(r, _) | View::Unordered(r, ..)) if !crate::ambient::depth_srv() => r,
                _ => return None,
            };
            let start = match self.ambient_tables.iter().find(|m| m.0 == slot) {
                Some(m) => m.1,
                None => self.user_value(true, slot, RootType::Table, 0),
            };
            let host = crate::resource::host_resource(resource as This)?;
            // SAFETY: a live resource.
            let desc = unsafe { host.GetDesc() };
            Some((desc, heap.gpu_handle((start + offset * 4) / 32)))
        };
        let at = match role {
            Role::Resolve => LIGHT,
            Role::Radiance => RADIANCE,
            Role::Air => AIR,
            Role::Reflect => REFLECTIONS,
            Role::Sky => return Recorded::Nothing,
        };
        let Some((of, image)) = entry(ResourceType::Uav, at) else {
            once!(?role, "no stand-in for the indirect light: missing image UAV");
            return Recorded::Nothing;
        };
        let depth = match role {
            Role::Resolve => {
                let Some((seen, depth)) = entry(ResourceType::Srv, DEPTH) else {
                    once!(?role, "no stand-in for the indirect light: missing depth SRV");
                    return Recorded::Nothing;
                };
                if (seen.Width, seen.Height) != (of.Width, of.Height) {
                    once!(?role, "no stand-in for the indirect light: depth dimensions differ");
                    return Recorded::Nothing;
                }
                Some(depth)
            }
            Role::Radiance | Role::Air | Role::Reflect | Role::Sky => {
                // Legacy A/B path bound the image UAV to the unused depth SRV table.
                (!crate::ambient::depth_srv()).then_some(image)
            }
        };
        // (R32_UINT holding R9G9B9E5; R11G11B10_FLOAT.)
        let format = if matches!(role, Role::Resolve | Role::Reflect) { 42 } else { 26 };
        let volume = of.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
        if of.Format.0 != format || volume != (role == Role::Air) {
            once!(?role, format = of.Format.0, "no stand-in for the indirect light: another image");
            return Recorded::Nothing;
        }
        crate::ambient::after(list, role, &Views {
            image,
            depth,
            size: [of.Width as u32, of.Height],
            slices: u32::from(of.DepthOrArraySize),
        })
    }

    /// What a draw or dispatch runs, for the device-removed report
    /// (diagnostics): the pipeline, then per stage the user data it gets
    /// (with the view at that heap index, if one is), the host addresses
    /// of its root views and the views its tables name.
    #[cfg(feature = "diagnostics")]
    fn op_text(&self, kind: String, compute: bool) -> String {
        use std::fmt::Write;
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return kind;
        };
        let mut text = format!("{kind} {}", p.name);
        // What it draws into (a dispatch writes through its views below).
        if !compute {
            let described = |t: usize| {
                crate::resource::host_made(t as This).map(|r| {
                    // SAFETY: a live resource.
                    let d = unsafe { r.GetDesc() };
                    format!("{t:#x} {}x{} f{}", d.Width, d.Height, d.Format.0)
                })
            };
            let targets: Vec<String> = self.targets.iter().filter_map(|&t| described(t)).collect();
            let _ = write!(text, " targets {targets:?} depth {:?} state [{}]", described(self.depth), p.state);
            // The title's scissor and viewport at this draw (the first of
            // each): the title draws what it sees through a
            // portal (a window, from inside a room) under the portal's
            // rectangle, and the listing did not say which draws those are.
            if let Some(r) = self.scissors.first() {
                let _ = write!(text, " scissor [{} {} {} {}]", r.left, r.top, r.right, r.bottom);
            }
            if let Some(v) = self.viewports.first() {
                let _ = write!(
                    text,
                    " viewport [{} {} {} {} depth {}..{}]",
                    v.TopLeftX, v.TopLeftY, v.Width, v.Height, v.MinDepth, v.MaxDepth
                );
            }
        }
        let views = (self.heaps[0] != 0)
            .then(|| crate::descriptor::heap(self.heaps[0] as This).host())
            .flatten();
        for stage in &p.stages {
            let t = stage.translated();
            let _ = write!(text, " | {}:", stage.shader.hash);
            for u in &t.host.user_data {
                let v = match u.root {
                    RootType::Other(kind) => self.host_word(compute, kind, u.slot, u.dword, None),
                    _ => self.user_value(compute, u.slot, u.root, u.dword),
                };
                let _ = write!(text, " u{}={v:#x}", u.index);
                let index = if u.root == RootType::Table { v / 32 } else { v };
                if let Some(slot) = views.and_then(|h| h.describe_slot(index)) {
                    let _ = write!(text, " [heap {index}: {slot}]");
                }
            }
            for &(slot, _) in stage.root_cbvs.iter().chain(&stage.root_srvs).chain(&stage.root_uavs) {
                if let Some(Root::View(address)) = self.roots_ref(compute).get(usize::from(slot)) {
                    let host = crate::shadow::find(*address, 1)
                        .map(|s| (s.gpu(*address), s.left(*address)));
                    let _ = write!(text, " root{slot}={address:#x} host {host:#x?}");
                }
            }
        }
        let _ = write!(text, " tables {:?}", self.reads(compute));
        if !compute && !list_slots().is_empty() {
            text.push_str(&self.slots_text());
        }
        text
    }

    /// For the frame listing, after a draw whose shader `VICTORY_LIST_SLOTS`
    /// names: the heap slots it will pick textures from by index, and what
    /// the title and the host hold there (one `~slot` line each), with the
    /// words they were read from (`~raw` lines, to decode offline what is
    /// not decoded here).
    ///
    /// Where the slots are, for the title's character shaders
    /// (`PS_DeferredPedTexturedNC`, from their native code): in the small
    /// buffers and constants of the draw's own table (every word of those
    /// that names a texture view gets a line); in the material record, at
    /// the byte offset the draw's constants (table 1, dword 56) hold at
    /// 0x1c, of the buffer at table 0, dword 160; and in the record at the
    /// byte offset the second root constant holds of the buffer at table 0,
    /// dword 688. A word that is a small number by chance and names a
    /// texture gets a line too.
    #[cfg(feature = "diagnostics")]
    fn slots_text(&self) -> String {
        use std::fmt::Write;
        const MATERIALS: u32 = 160;
        const GLOBAL: u32 = 688;
        const DRAW_CONSTANTS: u32 = 56;
        let wanted = list_slots();
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return String::new();
        };
        let Some(stage) = p.stages.iter().find(|s| wanted.iter().any(|w| s.shader.hash.starts_with(w.as_str())))
        else {
            return String::new();
        };
        let Some(heap) = self
            .heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| !h.samplers())
        else {
            return String::new();
        };
        let t = stage.translated();
        let mut text = String::new();
        let entry = |slot: u8, dwords: u32| -> Option<View> {
            let Some(Root::Table(table)) = self.roots_ref(false).get(usize::from(slot)) else {
                return None;
            };
            crate::descriptor::view(table + u64::from(dwords) * 4)
        };
        let mut material = None;
        for u in t.used.iter().filter(|u| u.root == RootType::Table && u.kind != ResourceType::Sampler) {
            let label = format!("s{}+{}", u.slot, u.table_offset_dwords);
            let Some(view) = entry(u.slot, u.table_offset_dwords) else {
                let _ = write!(text, "\n    ~table {label} no view");
                continue;
            };
            let range = match &view {
                View::Constant(address, size) => Some((*address, u64::from(*size))),
                other => crate::descriptor::host::buffer_range(other),
            };
            match range {
                // A small buffer or constants: its words.
                Some((address, len)) if len <= 2048 => {
                    Self::slot_words(&mut text, heap, &label, address, len as usize);
                    if u.slot == 1 && u.table_offset_dwords == DRAW_CONSTANTS && len >= 0x20 {
                        let mut word = [0u8; 4];
                        if crate::host::read_into((address + 0x1c) as *const u8, &mut word) {
                            material = Some(u32::from_le_bytes(word));
                        }
                    }
                }
                Some(_) => {}
                // A texture read through the table: the title slot it sits in.
                None => {
                    let Some(Root::Table(table)) = self.roots_ref(false).get(usize::from(u.slot)) else {
                        continue;
                    };
                    match heap.index(table + u64::from(u.table_offset_dwords) * 4) {
                        Some(index) => text.push_str(&Self::slot_line(heap, &format!("table:{label}"), 0, index)),
                        None => {
                            let _ = write!(text, "\n    ~table {label} title=[{}]", view_state(Some(&view)));
                        }
                    }
                }
            }
        }
        let uses = |slot: u8, dwords: u32| {
            t.used.iter().any(|u| u.root == RootType::Table && u.slot == slot && u.table_offset_dwords == dwords)
        };
        if let Some(at) = material
            && uses(0, MATERIALS)
            && let Some((base, len)) = entry(0, MATERIALS).as_ref().and_then(crate::descriptor::host::buffer_range)
        {
            let at = u64::from(at);
            let _ = write!(text, "\n    ~material record at {at:#x} of the buffer at {base:#x} bytes {len}");
            if at + 64 <= len {
                Self::slot_words(&mut text, heap, "M", base + at, 64);
            }
            if at + 1936 + 512 <= len {
                Self::slot_words(&mut text, heap, "M+1936", base + at + 1936, 512);
            }
        }
        if uses(0, GLOBAL)
            && let Some(slot) = t.used.iter().find(|u| u.root == RootType::Constants).map(|u| u.slot)
            && let Some(Root::Constants(words)) = self.roots_ref(false).get(usize::from(slot))
            && let Some(&at) = words.get(1)
            && let Some((base, len)) = entry(0, GLOBAL).as_ref().and_then(crate::descriptor::host::buffer_range)
        {
            let at = u64::from(at);
            let _ = write!(text, "\n    ~root constants {words:08x?}: record at {at:#x} of the buffer at {base:#x} bytes {len}");
            if at + 64 <= len {
                Self::slot_words(&mut text, heap, "G", base + at, 64);
            }
        }
        text
    }

    /// Up to 512 bytes of title memory at `address` as hex words (a `~raw`
    /// line), and a `~slot` line for every word of them that names a
    /// texture view in `heap`.
    #[cfg(feature = "diagnostics")]
    fn slot_words(text: &mut String, heap: &crate::descriptor::Heap, label: &str, address: u64, len: usize) {
        use std::fmt::Write;
        let mut bytes = vec![0u8; len.min(512) & !3];
        if bytes.is_empty() || !crate::host::read_into(address as *const u8, &mut bytes) {
            let _ = write!(text, "\n    ~raw {label} at {address:#x} bytes {len}: unreadable");
            return;
        }
        let words: Vec<u32> =
            bytes.chunks_exact(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
        let _ = write!(text, "\n    ~raw {label} at {address:#x} bytes {len}:");
        for w in &words {
            let _ = write!(text, " {w:08x}");
        }
        for (i, &index) in words.iter().enumerate() {
            let names = index != 0
                && heap
                    .handle(index)
                    .and_then(crate::descriptor::view)
                    .as_ref()
                    .is_some_and(crate::descriptor::host::is_texture_view);
            if names {
                text.push_str(&Self::slot_line(heap, label, i * 4, index));
            }
        }
    }

    /// One `~slot` line: where the slot number was read (`from`, byte
    /// `at`), what the title's heap holds in slot `index` with the state
    /// of that texture ([`view_state`]), what the host slot was made from,
    /// and what the queue of textures picked by index knows of it.
    #[cfg(feature = "diagnostics")]
    fn slot_line(heap: &crate::descriptor::Heap, from: &str, at: usize, index: u32) -> String {
        let title = heap.handle(index).and_then(crate::descriptor::view);
        let host: String = heap
            .host()
            .and_then(|h| h.describe_slot(index))
            .unwrap_or_else(|| "none".into())
            .chars()
            .take(90)
            .collect();
        let queue = match heap.host() {
            Some(h) => h.texture_slot_state(index, crate::frame::current()),
            None => "no host heap".into(),
        };
        format!(
            "\n    ~slot from={from}+{at:#x} slot={index} title=[{}] host=[{host}] queue=[{queue}]",
            view_state(title.as_ref())
        )
    }

    /// A mesh draw under `VICTORY_MESH_TEST=scissor` rasterises one pixel:
    /// the scissors before it (`on`), the title's after it.
    fn mesh_scissor(&self, list: &HostList, on: bool) {
        if mesh_test() != 2 {
            return;
        }
        if on {
            let one = RECT { left: 0, top: 0, right: 1, bottom: 1 };
            crate::draw::scissors(list, &vec![one; self.scissors.len().max(1)]);
        } else if !self.scissors.is_empty() {
            crate::draw::scissors(list, &self.scissors);
        }
    }

    /// Runs a mesh dispatch of `x` groups on the host (the title's mesh
    /// programs are one-dimensional).
    pub(crate) fn dispatch_mesh(&mut self, list: &HostList, x: u32) {
        #[cfg(feature = "diagnostics")]
        let mut census = self.census(crate::draw_census::Command::Mesh);
        #[cfg(feature = "diagnostics")]
        if census.is_some() { self.census_no_pipeline = false; }
        self.window = None;
        #[cfg(feature = "diagnostics")]
        self.trace("mesh", x, 0);
        let ran = mesh_test() != 1
            && mesh_kept(self.pipeline)
            && self.prepare_for(list, false, true)
            && match list.list.cast::<ID3D12GraphicsCommandList6>() {
                Ok(l6) => {
                    #[cfg(feature = "diagnostics")]
                    list.note_op(|| self.op_text(format!("mesh {x}"), false));
                    self.mesh_scissor(list, true);
                    #[cfg(feature = "diagnostics")]
                    if let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) {
                        list.ran_indirect(p.pso.as_raw() as usize, &p.name, crate::host::indirects::DIRECT, x, &self.user);
                    }
                    // (The host takes 65,535 groups in a dimension: more is
                    // undefined there.)
                    if x > 65_535 {
                        once!(x, "a mesh dispatch of more groups than the host takes: cut");
                        list.missed_draw();
                    }
                    // SAFETY: an open list with everything set.
                    unsafe { l6.DispatchMesh(x.min(65_535), 1, 1) };
                    self.drew(crate::pipeline::host_pipeline(self.pipeline as This));
                    self.mesh_scissor(list, false);
                    DRAWN.fetch_add(1, Ordering::Relaxed);
                    true
                }
                Err(_) => false,
            };
        if !ran {
            list.missed_draw();
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            note_dropped(self.pipeline);
        }
        #[cfg(feature = "diagnostics")]
        if let Some(c) = &mut census {
            c.submitted = ran;
            c.no_pipeline = self.census_no_pipeline;
        }
    }

    /// The walls trace (`crate::host::walls_trace`): one log line per
    /// frame with the draws of its main pass (four or more colour targets)
    /// by scissor rectangle, and how often each of the title's culling
    /// programs was dispatched. The title clips what it draws
    /// through a window or door to that opening's rectangle while it holds
    /// the camera to be in a room (run 182, frame 1529: 1,386 draws under
    /// `531 0 1789 1337`); in a launch without the room's walls the same
    /// shot has no such rectangle (run 187, frame 1414). The line shows
    /// the frame in which that changes.
    fn walls_census(&self, p: &HostPipeline, compute: bool) {
        const CULL: [(&str, &str); 9] = [
            ("55679a0547649d0b", "tree"),
            ("89d08e561897d4e5", "tree_imposter"),
            ("9209777e8face9dd", "grass"),
            ("17af15c4015cb4b6", "prop"),
            ("fdd56d97a806bcca", "prop_nocull"),
            ("42f717f1b4d18e94", "simple"),
            ("1c4b3c0547e3e6fa", "slod"),
            ("9146291b38ea9ce1", "meshlet_args"),
            ("42683eebec081520", "depth_pyramid_cpu_occlusion"),
        ];
        type Census = (u64, std::collections::BTreeMap<[i32; 4], u32>, [u32; 9]);
        static CENSUS: std::sync::Mutex<Census> =
            std::sync::Mutex::new((u64::MAX, std::collections::BTreeMap::new(), [0; 9]));
        let frame = crate::frame::current();
        let mut census = CENSUS.lock().unwrap_or_else(|e| e.into_inner());
        if census.0 != frame {
            let draws: u32 = census.1.values().sum();
            if draws > 0 {
                let mut rects: Vec<([i32; 4], u32)> = census.1.iter().map(|(r, n)| (*r, *n)).collect();
                rects.sort_unstable_by(|a, b| b.1.cmp(&a.1));
                let scissors: Vec<String> = rects
                    .iter()
                    .take(5)
                    .map(|(r, n)| format!("{} {} {} {} x{n}", r[0], r[1], r[2], r[3]))
                    .collect();
                let counts = census.2;
                let culling: Vec<String> = CULL
                    .iter()
                    .zip(counts)
                    .filter(|(_, n)| *n > 0)
                    .map(|(c, n)| format!("{}={n}", c.1))
                    .collect();
                tracing::info!(
                    frame = census.0,
                    main_pass_draws = draws,
                    rectangles = rects.len(),
                    scissors = ?scissors,
                    culling = ?culling,
                    "walls trace: the frame's main pass by scissor rectangle, and its culling dispatches"
                );
            }
            census.0 = frame;
            census.1.clear();
            census.2 = [0; 9];
        }
        if compute {
            for (i, c) in CULL.iter().enumerate() {
                if p.stages.iter().any(|s| s.shader.hash.as_str() == c.0) {
                    census.2[i] += 1;
                }
            }
        } else if self.targets.iter().filter(|&&t| t != 0).count() >= 4 {
            let r = self.scissors.first().map_or([0; 4], |r| [r.left, r.top, r.right, r.bottom]);
            *census.1.entry(r).or_insert(0) += 1;
        }
    }

    /// [`readable`] for a table view, passed over when this list has already
    /// made it readable and [`draw_fast`] is on.
    fn readable(&mut self, list: &HostList, kind: ResourceType, view: &View) {
        readable_seen(list, kind, view, draw_fast().then_some(&mut self.seen));
    }

    fn roots_ref(&self, compute: bool) -> &Vec<Root> {
        if compute {
            &self.compute
        } else {
            &self.graphics
        }
    }

    fn table_entry(&mut self, list: &HostList, u: &UsedResource, compute: bool) {
        let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(u.slot)) else {
            return;
        };
        let handle = table + u64::from(u.table_offset_dwords) * 4;
        let Some(heap) = self.heap_of(handle) else {
            return;
        };
        let (Some(host), Some(index)) = (heap.host(), heap.index(handle)) else {
            return;
        };
        if let Some(view) = host.mirror(index, handle, true) {
            self.readable(list, u.kind, &view);
            // Up to date by this draw: not the texture pass's to make.
            if crate::descriptor::host::is_texture_view(&view) {
                host.texture_slot_tabled(index, true);
            } else {
                host.slot_tabled(index);
            }
        }
    }

    /// The descriptors a shader reads through tables. Tables holding a
    /// constant buffer are made afresh for the draw in dynamic slots, with
    /// the constant data copied to upload memory when the list is
    /// submitted: the host wants constant buffers 256-byte aligned, the
    /// console only 16. Returns those tables' new byte offsets by root
    /// parameter; the other tables' slots are made from the title's.
    ///
    /// Within a list, the same table holding the same descriptors is made
    /// once: its constant data is copied at submission either way, and the
    /// big tables the world binds would otherwise take hundreds of slots per
    /// draw, wrapping the dynamic slots onto lists not yet submitted.
    ///
    /// `half`: the table descriptors the shader moves sixteen bits a
    /// channel as unsigned integers (`HostShader::half_views`). A table
    /// with a 16-bit float or signed buffer view at one of them is made
    /// afresh as well, with that view in the unsigned format of the same
    /// layout (`descriptor::host::half_view`): the title's own slot keeps
    /// the title's format for the shaders that read it as floats.
    pub(crate) fn tables(
        &mut self,
        list: &HostList,
        used: &[UsedResource],
        indexed: &[RootIndexedView],
        half: &[(u8, u32)],
        compute: bool,
    ) -> Few<(u8, u32), 16> {
        let tables = |u: &&UsedResource| u.root == RootType::Table;
        let mut fresh: Few<u8, 16> = Few::default();
        for u in used.iter().filter(tables).filter(|u| u.kind == ResourceType::Cbv) {
            if !fresh.contains(&u.slot) {
                fresh.push(u.slot);
            }
        }
        // The view shown in place of the title's at dword `at` of the table
        // in root parameter `slot`, if the shader moves halves there and
        // the title's view is a 16-bit float or signed buffer view (ka1qux
        // f159f825, after victory-fork PR #927).
        let halved = |state: &Self, slot: u8, at: u32| -> Option<View> {
            if !half.contains(&(slot, at)) {
                return None;
            }
            let Some(&Root::Table(table)) = state.roots_ref(compute).get(usize::from(slot)) else {
                return None;
            };
            crate::descriptor::host::half_view(&crate::descriptor::view(table + u64::from(at) * 4)?)
        };
        for &(slot, at) in half {
            let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(slot)) else {
                continue;
            };
            let Some(view) = crate::descriptor::view(table + u64::from(at) * 4) else {
                continue;
            };
            if crate::descriptor::host::half_view(&view).is_some() {
                if !fresh.contains(&slot) {
                    fresh.push(slot);
                }
            } else if let Some(format) = crate::descriptor::host::half_inexact(&view) {
                once!(
                    format,
                    "a shader moves a buffer's 16-bit channels as integers through a view whose values the console converts: they are read and written unconverted"
                );
            }
        }
        // Tables reaching past a host heap smaller than the title's (the
        // host's limit, 1,000,000 views on NVIDIA) are made afresh too: the
        // title's slots there have no host slot of their own.
        for u in used.iter().filter(tables) {
            if fresh.contains(&u.slot) {
                continue;
            }
            let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(u.slot)) else {
                continue;
            };
            let end = table + u64::from(u.table_offset_dwords) * 4;
            let Some(heap) = self.heap_of(table) else {
                continue;
            };
            let (Some(host), Some(index)) = (heap.host(), heap.index(end)) else {
                continue;
            };
            if index >= host.count() {
                fresh.push(u.slot);
            }
        }
        fresh.sort_unstable();
        for u in used.iter().filter(tables) {
            if !fresh.contains(&u.slot) {
                self.table_entry(list, u, compute);
            }
        }
        let mut made = Few::default();
        for &slot in fresh.iter() {
            let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(slot)) else {
                continue;
            };
            // (Their places among `used`.)
            let mut places: Few<u16, 32> = Few::default();
            for (i, _) in used.iter().enumerate().filter(|(_, u)| tables(u) && u.slot == slot) {
                places.push(i as u16);
            }
            let entries = || places.iter().map(|&i| &used[usize::from(i)]);
            let Some(heap) = self.heap_of(table) else {
                continue;
            };
            if heap.samplers() || (table - heap.start) % 32 != 0 {
                continue;
            }
            let Some(host) = heap.host() else {
                continue;
            };
            let mut selected: Vec<u32> = indexed
                .iter()
                .filter(|index| index.table_slot == slot)
                .map(|index| {
                    let constant = self.user_value(
                        compute,
                        index.constant_slot,
                        RootType::Constants,
                        index.constant_dword,
                    );
                    // The shader adds i32 byte offsets and shifts by 5.
                    index.byte_offset.wrapping_add(constant << index.shift) / 32
                })
                .collect();
            // The descriptors the shader moves halves through are made too,
            // and the table reaches them: they may lie past the range starts
            // the entries give (a range of several views names only its
            // first; review on #927).
            selected.extend(
                half.iter()
                    .filter(|&&(s, _)| s == slot)
                    .map(|&(_, at)| at / 8),
            );
            selected.sort_unstable();
            selected.dedup();
            let n = entries()
                .map(|u| u.table_offset_dwords / 8)
                .chain(selected.last().copied())
                .max()
                .unwrap_or(0)
                + 1;
            let last = table.checked_add(u64::from(n - 1) * 32);
            if n > crate::descriptor::host::DYNAMIC
                || last.and_then(|handle| heap.index(handle)).is_none()
            {
                once!(slot, n, "fresh descriptor table exceeds the available span");
                continue;
            }
            // The table and what its entries hold (record words).
            let key = {
                let mut h = RecordHash::default();
                for k in 0..n {
                    let at = table + u64::from(k) * 32;
                    // SAFETY: a descriptor slot in title memory.
                    h.add(unsafe { (at as *const [u32; 3]).read_unaligned() });
                    // (Another table than the same slots made for a shader
                    // that reads them in the title's formats.)
                    if half.contains(&(slot, k * 8)) {
                        h.add([0x4841_4c46, k, 0]);
                    }
                }
                (table, n, h.0)
            };
            // Who reads of it, and as what, as far as [`readable`] goes by it.
            let reader = (used.as_ptr() as usize, used.len(), STORES.get(), TESTED_DEPTH.get().0);
            // The title's own slots of this table: only tables past them
            // can be shared with another list.
            let title_first = heap.index(table).filter(|first| first + n <= host.count());
            let frame = crate::frame::current();
            if title_first.is_none()
                && let std::collections::hash_map::Entry::Vacant(entry) = self.fresh_tables.entry(key)
                && let Some(first) = host.join_table(key, frame)
            {
                entry.insert(FreshTable { first, epoch: 0, ready: Vec::new(), raw_cbvs: Vec::new(), raw_cbv_bindings: 0 });
                self.dynamic.push((std::ptr::from_ref(heap) as usize, host.id(), first, n));
                crate::descriptor::host::slot_wait::SHARED_TABLES.fetch_add(1, Ordering::Relaxed);
                crate::descriptor::host::slot_wait::SHARED_SLOTS.fetch_add(u64::from(n), Ordering::Relaxed);
            }
            if let Some(known) = self.fresh_tables.get_mut(&key) {
                let first = known.first;
                if crate::port_cbv::on() { crate::port_cbv::bound(u64::from(known.raw_cbv_bindings)); }
                // This reader had it brought up to date, and nothing in the
                // list changed since: nothing to do again.
                let once = ready_once() && selected.is_empty() && entries().all(|u| u.kind != ResourceType::Uav);
                if once
                    && known.epoch == list.epoch()
                    && let Some((_, depth)) = known.ready.iter().find(|(r, _)| *r == reader)
                {
                    if *depth {
                        TESTED_DEPTH.set((reader.3, true));
                    }
                    made.push((slot, first * 32));
                    continue;
                }
                // from avatarmanz 3920dc26b, adapted: copied CBs need the
                // same refresh/retention as SRVs, including cached tables.
                if crate::port_cbv::on() {
                    for (shadow, address, size) in &known.raw_cbvs {
                        shadow.refresh(list, *address, u64::from(*size));
                    }
                }
                let depth_before = TESTED_DEPTH.get();
                TESTED_DEPTH.set((depth_before.0, false));
                for u in entries().filter(|u| u.kind != ResourceType::Cbv) {
                    let handle = table + u64::from(u.table_offset_dwords) * 4;
                    if let Some(view) = crate::descriptor::view(handle) {
                        readable_seen(list, u.kind, &view, draw_fast().then_some(&mut self.seen));
                    }
                }
                for k in selected {
                    if entries().any(|u| u.table_offset_dwords / 8 == k) {
                        continue;
                    }
                    let handle = table + u64::from(k) * 32;
                    if let Some(view) = crate::descriptor::view(handle)
                        && let Some(kind) = view_kind(&view)
                    {
                        readable_seen(list, kind, &view, draw_fast().then_some(&mut self.seen));
                    }
                }
                let depth = TESTED_DEPTH.get().1;
                TESTED_DEPTH.set((depth_before.0, depth_before.1 || depth));
                if once && let Some(known) = self.fresh_tables.get_mut(&key) {
                    // (The epoch as it is now: what this changed itself it
                    // need not do again.)
                    let epoch = list.epoch();
                    if known.epoch != epoch {
                        known.epoch = epoch;
                        known.ready.clear();
                    }
                    if known.ready.len() < 16 {
                        known.ready.push((reader, depth));
                    }
                }
                made.push((slot, first * 32));
                continue;
            }
            let Some(first) = host.dynamic_or_settle(n) else {
                // No room: the draw must not run with the title's own
                // offsets (slots never made for it); `bind` drops it.
                made.push((slot, u32::MAX));
                continue;
            };
            self.fresh_tables.insert(key, FreshTable { first, epoch: 0, ready: Vec::new(), raw_cbvs: Vec::new(), raw_cbv_bindings: 0 });
            self.dynamic
                .push((std::ptr::from_ref(heap) as usize, host.id(), first, n));
            // They are such a table's, whatever they hold. (Of a big one,
            // which may lie over slots shaders pick by index, only the ones
            // the shader names.)
            if let Some(title) = title_first {
                for k in (0..n).filter(|&k| n <= 64 || entries().any(|u| u.table_offset_dwords / 8 == k)) {
                    host.slot_tabled(title + k);
                }
            }
            let list_views = crate::descriptor::host::list_views();
            if self.recording == 0 {
                static NEXT: AtomicU64 = AtomicU64::new(1);
                self.recording = NEXT.fetch_add(1, Ordering::Relaxed);
            }
            let recording = self.recording;
            let mut constant = false;
            // The whole range: a shader may index past the entries its
            // used-resource list names (descriptor arrays).
            for k in 0..n {
                let index = first + k;
                // A view this list has made before: its descriptor copied,
                // and nothing more if nothing changed in the list since.
                // (Not where the shader moves halves: the list's copy is the
                // view in the title's format, not the unsigned twin `halved`
                // shows; adapted from ka1qux f159f825, whose tree has no
                // list views.)
                if list_views
                    && !half.contains(&(slot, k * 8))
                    && let Some(words) = crate::descriptor::record_at(table + u64::from(k) * 32)
                    && let Some(mut listed) = host.make_listed(recording, words, index)
                {
                    let kind = entries()
                        .find(|u| u.table_offset_dwords / 8 == k)
                        .map(|u| u.kind)
                        .or_else(|| selected.binary_search(&k).ok().and(listed.kind));
                    let was = (listed.ready, listed.tabled);
                    if let Some(kind) = kind {
                        let tested = TESTED_DEPTH.get();
                        if kind == ResourceType::Srv && listed.ready.0 == list.epoch() && listed.ready.1 == tested.0 {
                            if listed.ready.2 {
                                TESTED_DEPTH.set((tested.0, true));
                            }
                        } else if let Some(view) = crate::descriptor::host::listed_view(recording, words) {
                            TESTED_DEPTH.set((tested.0, false));
                            self.readable(list, kind, &view);
                            let depth = TESTED_DEPTH.get().1;
                            TESTED_DEPTH.set((tested.0, tested.1 || depth));
                            if kind == ResourceType::Srv {
                                listed.ready = (list.epoch(), tested.0, depth);
                            }
                        }
                    }
                    if let Some(title) = title_first
                        && listed.texture
                        && listed.tabled != Some((title + k, kind.is_some()))
                    {
                        listed.tabled = Some((title + k, kind.is_some()));
                        host.texture_slot_tabled(title + k, kind.is_some());
                        if kind.is_some() {
                            host.mirror_after(list, title + k, table + u64::from(k) * 32);
                        }
                    }
                    if was != (listed.ready, listed.tabled) {
                        crate::descriptor::host::note_listed(recording, words, listed);
                    }
                    continue;
                }
                let used = entries().find(|u| u.table_offset_dwords / 8 == k);
                match crate::descriptor::view(table + u64::from(k) * 32) {
                    Some(View::Constant(address, size)) => {
                        // Keep CB tables list-local, including copied raw views:
                        // their descriptors must keep the exact copy refreshed.
                        constant = true;
                        // from avatarmanz 3920dc26b, adapted to ordinary host/card
                        // copies when port 1 is OFF. Refresh once per range at
                        // submission instead of filling per-view scratch memory.
                        if crate::port_cbv::on() {
                            {
                                crate::port_cbv::bound(1);
                                self.fresh_tables.get_mut(&key).unwrap().raw_cbv_bindings += 1;
                                if let Some(shadow) = crate::shadow::find(address, u64::from(size))
                                    .filter(|s| crate::port_cbv::source_allowed(s.in_place()))
                                    && host.constant_raw_at(index, &shadow.buffer, shadow.gpu(address), size)
                                {
                                    shadow.refresh(list, address, u64::from(size));
                                    crate::port_cbv::avoided(u64::from(size), shadow.in_place());
                                    self.fresh_tables.get_mut(&key).unwrap().raw_cbvs.push((shadow, address, size));
                                    continue;
                                }
                            }
                            crate::port_cbv::fallback();
                        }
                        let Some((buffer, gpu, to)) = list.scratch_held(u64::from(size)) else {
                            if crate::port_cbv::on() && victory_shader::emit::raw_views() == 0 { host.null_raw_at(index); }
                            else { host.make_null(index); }
                            continue;
                        };
                        let slot = (std::ptr::from_ref(heap) as usize, index);
                        list.defer_constants(to, address as *const u8, size as usize, slot);
                        host.constant_at(index, &buffer, gpu, size);
                    }
                    Some(view) => {
                        match halved(self, slot, k * 8) {
                            Some(shown) => host.make_at(index, &shown),
                            None => host.make_at(index, &view),
                        }
                        let kind = used.map(|u| u.kind).or_else(|| {
                            selected.binary_search(&k).ok().and_then(|_| view_kind(&view))
                        });
                        if let Some(kind) = kind {
                            self.readable(list, kind, &view);
                        }
                        // The title's slot is a table's: out of the queue
                        // of textures picked by index if the draw read it
                        // (its texture is up to date now), and made in
                        // place as the texture pass would have made it,
                        // for a shader that picks it by index all the same.
                        if let Some(title) = title_first
                            && crate::descriptor::host::is_texture_view(&view)
                        {
                            host.texture_slot_tabled(title + k, kind.is_some());
                            if kind.is_some() {
                                host.mirror_after(list, title + k, table + u64::from(k) * 32);
                            }
                        }
                    }
                    None => {
                        host.make_null(index);
                        if used.is_some() {
                            once!(slot, "a table entry without a view");
                        }
                    }
                }
            }
            if !constant && title_first.is_none() {
                crate::descriptor::host::slot_wait::PAST.fetch_add(1, Ordering::Relaxed);
                crate::descriptor::host::slot_wait::PAST_SLOTS.fetch_add(u64::from(n), Ordering::Relaxed);
                // Every descriptor is ready before another list can join.
                host.offer_table(key, first, n, frame);
            }
            made.push((slot, first * 32));
        }
        made
    }

    /// The first draws, at debug level: what they bind and read
    /// (diagnostics builds).
    #[cfg(feature = "diagnostics")]
    fn trace(&self, kind: &str, count: u32, first: u32) {
        static TRACED: AtomicU64 = AtomicU64::new(0);
        if !tracing::enabled!(tracing::Level::DEBUG) {
            return;
        }
        let listed = crate::capture::listed(crate::queue::presented() + 1);
        let logged = listed || TRACED.fetch_add(1, Ordering::Relaxed) < 64;
        let targets: Vec<String> = self
            .targets
            .iter()
            .filter_map(|&t| crate::resource::host_made(t as This))
            .map(|t| {
                // SAFETY: a live resource.
                let d = unsafe { t.GetDesc() };
                format!("{}x{} f{}", d.Width, d.Height, d.Format.0)
            })
            .collect();
        let v = self.vertex[0];
        let line = format!(
            "{kind} {count} from {first} topology {} pipeline {:#x} targets {targets:?} vb {:#x}+{} stride {} reads {:?}",
            self.topology,
            self.pipeline,
            v.address,
            v.size,
            v.stride,
            self.reads(false)
        );
        if logged {
            tracing::debug!("draw {line}");
        }
        let mut frame = FRAME.lock().unwrap_or_else(|e| e.into_inner());
        if frame.len() < 256 {
            frame.push(line);
        }
    }

    /// What a draw's shaders read, one line per used resource (diagnostics
    /// builds).
    #[cfg(feature = "diagnostics")]
    fn reads(&self, compute: bool) -> Vec<String> {
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return vec!["no host pipeline".into()];
        };
        let mut out = Vec::new();
        for stage in &p.stages {
            let t = stage.translated();
            for u in &t.used {
                let what = match (u.root, self.roots_ref(compute).get(usize::from(u.slot))) {
                    (RootType::Table, Some(Root::Table(table))) => {
                        let handle = table + u64::from(u.table_offset_dwords) * 4;
                        describe(crate::descriptor::view(handle).as_ref())
                    }
                    (root, _) => format!("{root:?}"),
                };
                out.push(format!(
                    "{} {:?} s{}+{}: {what}",
                    stage.shader.hash, u.kind, u.slot, u.table_offset_dwords
                ));
            }
        }
        out
    }

    pub(crate) fn draw(
        &mut self,
        list: &HostList,
        vertices: u32,
        instances: u32,
        first: u32,
        first_instance: u32,
    ) {
        #[cfg(feature = "diagnostics")]
        let mut census = self.census(crate::draw_census::Command::Direct);
        #[cfg(feature = "diagnostics")]
        if census.is_some() { self.census_no_pipeline = false; }
        self.window = None;
        #[cfg(feature = "diagnostics")]
        self.trace("draw", vertices, first);
        let ready = self.prepare(list, false);
        // A pipeline with the rectangle geometry stage draws the title's
        // vertices as they are; any other gets its rectangles expanded.
        let rects = self.topology == RECTANGLES && !self.completes_rects();
        let ran = ready && (!rects || self.rectangles(list, vertices, first));
        if ran {
            // Rectangles were expanded into their own vertex buffers.
            let (count, from) = if rects {
                (vertices / 3 * 6, 0)
            } else {
                (vertices, first)
            };
            #[cfg(feature = "diagnostics")]
            list.note_op(|| self.op_text(format!("draw {count}x{instances}"), false));
            let frontend = if count == 3 && instances == 1 { self.native_frontend_viewport() } else { None };
            if let Some(viewport) = frontend { viewports(list, &[viewport]); }
            // SAFETY: an open list with everything set.
            unsafe {
                list.list
                    .DrawInstanced(count, instances, from, first_instance)
            };
            if frontend.is_some() { viewports(list, &self.viewports); }
            self.drew(crate::pipeline::host_pipeline(self.pipeline as This));
            DRAWN.fetch_add(1, Ordering::Relaxed);
        }
        if !ran {
            list.missed_draw();
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            note_dropped(self.pipeline);
        }
        #[cfg(feature = "diagnostics")]
        if let Some(c) = &mut census {
            c.submitted = ran;
            c.no_pipeline = self.census_no_pipeline;
        }
    }

    /// Whether the bound pipeline completes rectangles itself, in the
    /// geometry stage rectangle pipelines get (`HostPipeline::rects`).
    fn completes_rects(&self) -> bool {
        crate::pipeline::host_pipeline(self.pipeline as This).is_some_and(|p| p.rects)
    }

    // From pepezin-ai VIctory-NVIDIA (foxhound) 9d6300fa2; SR-only adaptation.
    /// With a 1440p output (`VICTORY_NATIVE_1440P=1`, set by the runner when
    /// it patches the image for it): the frontend's last triangle is drawn
    /// in output pixels, but some screens project it against the legacy
    /// 3840x2160 canvas; for that draw the viewport is the canvas, so that
    /// the projection lands on the 2560x1440 target. The scissor and target
    /// stay 1440p. From DexNom's fork (`State::native_frontend_viewport`,
    /// GPL-3.0-or-later).
    fn native_frontend_viewport(&self) -> Option<D3D12_VIEWPORT> {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ENABLED.get_or_init(|| std::env::var("VICTORY_NATIVE_1440P").as_deref() == Ok("1"))
            || self.depth != 0
        {
            return None;
        }
        let [viewport] = self.viewports.as_slice() else {
            return None;
        };
        if (viewport.TopLeftX, viewport.TopLeftY, viewport.Width, viewport.Height) != (0.0, 0.0, 2560.0, 1440.0) {
            return None;
        }
        let pipeline = crate::pipeline::host_pipeline(self.pipeline as This)?;
        if !pipeline.stages.iter().any(|stage| stage.shader.hash == "0602c2384acbb3b2")
            || !pipeline.stages.iter().any(|stage| stage.shader.hash == "a78d088fa55aa495")
        {
            return None;
        }
        let Root::Table(table) = self.roots_ref(false).first()? else {
            return None;
        };
        let View::Constant(address, 480) = crate::descriptor::view(table.checked_add(64)?)? else {
            return None;
        };
        let mut matrix = [0u8; 64];
        if !crate::host::read_into(address.checked_add(64)? as *const u8, &mut matrix) {
            return None;
        }
        #[rustfmt::skip]
        let legacy_projection: [f32; 16] = [
            2.0 / 3840.0, 0.0, 0.0, 0.0,
            0.0, -2.0 / 2160.0, 0.0, 0.0,
            0.0, 0.0, -1.0, 0.0,
            -1.0, 1.0, 0.0, 1.0,
        ];
        if !matrix.as_chunks::<4>().0.iter().zip(legacy_projection).all(|(word, expected)| f32::from_le_bytes(*word) == expected)
        {
            return None;
        }
        static FIRST: std::sync::Once = std::sync::Once::new();
        FIRST.call_once(|| tracing::info!("the frontend's legacy 4K projection drawn on the 1440p target"));
        Some(D3D12_VIEWPORT { Width: 3840.0, Height: 2160.0, ..*viewport })
    }

    /// Binds vertex buffers holding the rectangles of vertices `first..first
    /// + count` as triangles, made when the list is submitted.
    fn rectangles(&self, list: &HostList, count: u32, first: u32) -> bool {
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return false;
        };
        let rects = u64::from(count / 3);
        for slot in 0..32 {
            let elements: Vec<(u32, u32)> = p
                .inputs
                .iter()
                .filter(|e| e.slot == slot && !e.per_instance)
                .map(|e| (e.offset, e.format))
                .collect();
            if elements.is_empty() {
                continue;
            }
            let v = self.vertex[slot as usize];
            let stride = u64::from(v.stride);
            let from = v.address + u64::from(first) * stride;
            if v.address == 0
                || stride == 0
                || u64::from(first + count) * stride > u64::from(v.size)
                || crate::shadow::find(from, rects * 3 * stride).is_none()
            {
                once!(slot, "rectangle vertices outside their buffer");
                return false;
            }
            let Some((gpu, to)) = list.scratch(rects * 6 * stride) else {
                return false;
            };
            let (from, to, stride) = (from as usize, to as usize, stride as usize);
            let n = rects as usize;
            list.defer_host_read(from, n * 3 * stride, move || {
                // The vertices are read through the kernel, at submission; in
                // place only if that fails, with no change of mapping under
                // the read (see `crate::watch::title_memory_reading`): while
                // the world streams a change is under way most of the time,
                // and this is the thread that submits.
                let mut read = vec![0u8; n * 3 * stride];
                let held = (!crate::host::read_into(from as *const u8, &mut read)).then(crate::watch::title_memory_reading);
                // SAFETY: the vertices lie in a title buffer (checked when
                // recorded) and the scratch memory is the list's.
                let (src, dst) = unsafe {
                    (
                        if held.is_some() { std::slice::from_raw_parts(from as *const u8, n * 3 * stride) } else { &read[..] },
                        std::slice::from_raw_parts_mut(to as *mut u8, n * 6 * stride),
                    )
                };
                crate::primitive::expand_rects(src, dst, stride, &elements);
            });
            let view = D3D12_VERTEX_BUFFER_VIEW {
                BufferLocation: gpu,
                SizeInBytes: (rects * 6 * stride as u64) as u32,
                StrideInBytes: v.stride,
            };
            // SAFETY: an open list; the view names live scratch memory.
            unsafe { list.list.IASetVertexBuffers(slot, Some(&[view])) };
        }
        true
    }

    pub(crate) fn draw_indexed(
        &mut self,
        list: &HostList,
        indices: u32,
        instances: u32,
        first: u32,
        base: i32,
        first_instance: u32,
    ) {
        #[cfg(feature = "diagnostics")]
        let mut census = self.census(crate::draw_census::Command::Indexed);
        #[cfg(feature = "diagnostics")]
        if census.is_some() { self.census_no_pipeline = false; }
        self.window = None;
        #[cfg(feature = "diagnostics")]
        self.trace("indexed", indices, first);
        // Indexed rectangles are drawn by the rectangle geometry stage
        // alone (nothing expands them on the CPU).
        let lost = self.topology == RECTANGLES && !self.completes_rects();
        if lost {
            once!("indexed rectangles not drawn");
        }
        let ran = !lost && self.prepare(list, true);
        if ran {
            #[cfg(feature = "diagnostics")]
            list.note_op(|| self.op_text(format!("indexed {indices}x{instances}"), false));
            // SAFETY: an open list with everything set.
            unsafe {
                list.list
                    .DrawIndexedInstanced(indices, instances, first, base, first_instance)
            };
            self.drew(crate::pipeline::host_pipeline(self.pipeline as This));
            DRAWN.fetch_add(1, Ordering::Relaxed);
        }
        if !ran {
            list.missed_draw();
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            note_dropped(self.pipeline);
        }
        #[cfg(feature = "diagnostics")]
        if let Some(c) = &mut census {
            c.submitted = ran;
            c.no_pipeline = self.census_no_pipeline;
        }
    }
}

impl State {
    /// Shaders that can write buffers were recorded: arguments may be others
    /// from here on.
    fn buffers_written(&mut self) {
        match &mut self.batch {
            Some(batch) if batches() == 2 => batch.wrote = true,
            batch => *batch = None,
        }
    }

    /// A draw with the pipeline `p` was recorded (as [`State::buffers_written`]
    /// if its shaders can store to buffers).
    fn drew(&mut self, p: Option<&HostPipeline>) {
        if p.is_none_or(|p| p.stages.iter().any(|stage| stage.translated().stores)) {
            self.batch = None;
        }
    }

    /// A buffer was copied to: what was clamped of it ahead is clamped anew.
    pub(crate) fn copied(&mut self) {
        self.window = None;
        self.batch = None;
    }

    /// The title waits for earlier work (a barrier or a pipeline sync).
    pub(crate) fn synced(&mut self) {
        if self.batch.as_ref().is_some_and(|b| b.wrote) {
            self.batch = None;
        }
    }

    /// Where the clamped record of `kind` at `arguments` of the copy `args`
    /// is, from the open batch or a new one ([`batches`]). `None` if it
    /// cannot be clamped in one.
    fn batched(
        &mut self,
        list: &HostList,
        args: &std::sync::Arc<crate::shadow::Shadow>,
        arguments: u64,
        kind: u32,
    ) -> Option<(ID3D12Resource, u64)> {
        const BATCH_USE: usize = usize::MAX - 0x78;
        const DISPATCH: u32 = 2;
        // Another host list, or this one after its reset ([`windows`]).
        if list.first_use(BATCH_USE) {
            self.batch = None;
        }
        // A draw after dispatches waits for them.
        if kind != DISPATCH {
            self.synced();
        }
        let (id, offset) = (args.id(), args.offset(arguments));
        if let Some(b) = &mut self.batch
            && let Some(at) = b.table.place(id, offset, kind)
        {
            return Some((b.scratch.clone(), at));
        }
        self.batch = None;
        let (mut table, scratch) = crate::indirect::open_batch(list, (id, &args.buffer), &argument_copies(args))?;
        CLAMP_PASSES[1].fetch_add(1, Ordering::Relaxed);
        self.host_pipeline = 0;
        self.host_roots[1] = 0;
        let at = table.place(id, offset, kind)?;
        self.batch = Some(Batch { table, scratch: scratch.clone(), wrote: false });
        Some((scratch, at))
    }

    /// Indirect execution of a one-argument signature of `kind` (PC
    /// numbering: 0 draw, 1 indexed draw, 2 dispatch, 10 mesh dispatch) with
    /// records `stride` bytes apart at title address `arguments`, and the
    /// record count at `count` if the title gives one: the GPU reads them
    /// from the buffer's host copy, where earlier dispatches may have
    /// written them. False if it cannot run on the host.
    pub(crate) fn execute_indirect(
        &mut self,
        list: &HostList,
        (kind, stride, max): (u32, u32, u32),
        arguments: u64,
        count: Option<u64>,
    ) -> bool {
        #[cfg(feature = "diagnostics")]
        let mut census = self.census(crate::draw_census::Command::indirect(kind));
        // Skip before the argument clamp can mutate the indirect buffer.
        // From edsuuu VI-BR-PORT ab4571df0; the skip is compute-only and
        // precedes argument refreshes and every writer/flight declaration.
        if kind == 2 && crate::pipeline::skips_ray_only(self.pipeline as This) {
            return false;
        }
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            crate::pipeline::note_drop(self.pipeline as This);
            return false;
        }
        // As the CPU's copy of title memory holds the arguments: an earlier
        // dispatch may have written them on the card only.
        #[cfg(feature = "diagnostics")]
        let how = || {
            let records = max.clamp(1, 4);
            let mut bytes = vec![0u8; (stride.max(4) * records).min(256) as usize / 4 * 4];
            let read = crate::host::read_into(arguments as *const u8, &mut bytes);
            let words: Vec<u32> = bytes.chunks_exact(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
            let counted = count.and_then(|at| {
                let mut word = [0u8; 4];
                crate::host::read_into(at as *const u8, &mut word).then(|| u32::from_le_bytes(word))
            });
            format!(
                "indirect kind {kind} at {arguments:#x}{}{} {}",
                count.map_or(String::new(), |at| format!(", count at {at:#x}")),
                if read { "" } else { " (arguments not readable)" },
                crate::hit_fallback::args_text(stride, max, &words, counted)
            )
        };
        if crate::pipeline::is_builder(self.pipeline as This) && !crate::pipeline::builder_runs() {
            #[cfg(feature = "diagnostics")]
            self.log_hit_drop(how);
            return false;
        }
        const DRAW: u32 = 0;
        const INDEXED: u32 = 1;
        const DISPATCH: u32 = 2;
        const MESH: u32 = 10;
        #[cfg(feature = "diagnostics")]
        let why = |what: &str| crate::pipeline::note_why(format!("indirect kind {kind}: {what}"));
        #[cfg(not(feature = "diagnostics"))]
        let why = |_: &str| {};
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            #[cfg(feature = "diagnostics")]
            if let Some(c) = &mut census { c.no_pipeline = true; }
            #[cfg(feature = "diagnostics")]
            {
                crate::pipeline::note_drop(self.pipeline as This);
                self.log_hit_drop(how);
            }
            return false;
        };
        // Indirect rectangles (the title's tiled lighting, 256
        // indirect draws a frame, makes their corners from the vertex
        // number) are completed by the pipeline's geometry stage: the
        // arguments stay the title's, three vertices a rectangle. They
        // cannot be expanded on the CPU, which does not know their count.
        // shortcut: in a pipeline without that stage, a rectangle with no
        // per-vertex inputs is drawn as its first triangle (three vertices,
        // half of it), and one with vertex buffers is not drawn.
        let made_rects = !p.rects
            && kind == DRAW
            && self.topology == RECTANGLES
            && !p.inputs.iter().any(|e| !e.per_instance);
        if made_rects {
            once!("indirect rectangles without vertex inputs drawn as their first triangle");
        }
        let matches_kind = match kind {
            DRAW | INDEXED => {
                (self.topology != RECTANGLES || made_rects || p.rects) && !p.compute && !p.mesh
            }
            MESH => !p.compute && p.mesh,
            DISPATCH => p.compute,
            _ => false,
        };
        if !matches_kind {
            why(&format!(
                "pipeline mismatch (compute {}, mesh {}, topology {})",
                p.compute, p.mesh, self.topology
            ));
            return false;
        }
        let len = u64::from(stride) * u64::from(max.max(1));
        let Some(args) = crate::shadow::find_any(arguments, len) else {
            why("arguments outside title buffers");
            return false;
        };
        let counter = match count {
            Some(at) => match crate::shadow::find_any(at, 4) {
                Some(s) => Some((s, at)),
                None => {
                    why("count outside title buffers");
                    return false;
                }
            },
            None => None,
        };
        let Some(signature) = matches!(kind, DRAW | INDEXED | DISPATCH | MESH)
            .then(|| host_signature(kind, stride))
            .flatten()
        else {
            why("no host signature");
            return false;
        };
        if kind == MESH && (mesh_test() == 1 || !mesh_kept(self.pipeline)) {
            why("mesh draws are switched off (VICTORY_MESH_TEST=skip)");
            return false;
        }
        // From avatarmanz 15c3d0e: always alone for in-place arguments or
        // count. A batch opened after the last write was not sufficient.
        let ordered = in_place_order() && (args.in_place() || counter.as_ref().is_some_and(|(s, _)| s.in_place()));
        if ordered {
            self.batch = None;
            self.window = None;
        }
        // One record without a count: clamped in a batch (`batches`).
        let batch = if !ordered && batches() > 0 && max == 1 && count.is_none() {
            args.refresh(list, arguments, len);
            self.batched(list, &args, arguments, kind)
        } else {
            None
        };
        if batch.is_some() {
            self.window = None;
        }
        // A window of records clamped in one pass (`windows`): for single
        // records without a count buffer, drawn by shaders that store to no
        // buffer. Anything else ends the window: it uses the scratch buffer
        // or may write the arguments.
        const WINDOW_USE: usize = usize::MAX - 0x77;
        let offset = args.offset(arguments);
        let windowed = !ordered && windows()
            && kind != DISPATCH
            && max == 1
            && count.is_none()
            && !p.stages.iter().any(|stage| stage.translated().stores);
        // Another host list (a new one after a cut, or this one after its
        // reset) has another scratch buffer, or this one's with old bytes.
        if !windowed || list.first_use(WINDOW_USE) {
            self.window = None;
        }
        let same = |w: &Window| w.copy == args.id() && w.kind == kind && w.stride == stride;
        let hit = self
            .window
            .as_ref()
            .filter(|w| same(w) && offset >= w.base)
            .filter(|w| (offset - w.base) % u64::from(w.step) == 0 && (offset - w.base) / u64::from(w.step) < u64::from(w.records))
            .map(|w| (w.scratch.clone(), offset - w.base));
        let (bounded, at) = match batch.or(hit) {
            Some(hit) => hit,
            None => {
                // A record a short step after the last window's last one
                // (the same step as that window's, if it had one): the
                // title walks the buffer, so the ones that step apart
                // after it are clamped with it.
                let (step, records) = match &self.window {
                    Some(w) if windowed && same(w) => {
                        let last = w.base + u64::from(w.records - 1) * u64::from(w.step);
                        let step = offset.saturating_sub(last);
                        let walks = step >= u64::from(stride)
                            && step <= 256
                            && step % 4 == 0
                            && (w.records == 1 || step == u64::from(w.step));
                        if walks {
                            let fit = (args.left(arguments) / step).min(WINDOW_MOST) as u32;
                            (step as u32, (if w.records == 1 { 16 } else { w.records * 2 }).min(fit).max(1))
                        } else {
                            (stride, max)
                        }
                    }
                    _ => (stride, max),
                };
                args.refresh(list, arguments, len.max(u64::from(step) * u64::from(records)));
                if let Some((s, at)) = &counter {
                    s.refresh(list, *at, 4);
                }
                // Bounded first: the clamp binds a compute pipeline of its
                // own and copies clamped active records into a scratch
                // buffer at offset 0.
                let count_arg = counter.as_ref().map(|(s, at)| (&s.buffer, s.offset(*at)));
                // More than the record asked for: a window clamped ahead,
                // whose unfilled slots must not spend the list's budget.
                let bounded = if windowed && records > 1 {
                    crate::indirect::bound_ahead(list, (&args.buffer, offset), (kind, step, records))
                } else {
                    crate::indirect::bound(list, (&args.buffer, offset), count_arg, (kind, step, records))
                };
                let Some(bounded) = bounded else {
                    self.window = None;
                    why("not bounded (no clamp, or arguments not 4-byte aligned)");
                    return false;
                };
                CLAMP_PASSES[2].fetch_add(1, Ordering::Relaxed);
                self.host_pipeline = 0;
                self.host_roots[1] = 0;
                self.window = windowed.then(|| Window {
                    copy: args.id(),
                    kind,
                    stride,
                    step,
                    base: offset,
                    records,
                    scratch: bounded.clone(),
                });
                (bounded, 0)
            }
        };
        let ran = match kind {
            DRAW | INDEXED => self.prepare(list, kind == INDEXED),
            MESH => self.prepare_for(list, false, true),
            DISPATCH => self.bind(list, p, true),
            _ => false,
        };
        if !ran {
            #[cfg(feature = "diagnostics")]
            if let Some(c) = &mut census { c.no_pipeline = kind != DISPATCH && self.census_no_pipeline; }
            why("prepare failed");
            return false;
        }
        #[cfg(feature = "diagnostics")]
        list.note_op(|| {
            self.op_text(format!("indirect kind {kind} max {max} at {arguments:#x}"), kind == DISPATCH)
        });
        #[cfg(feature = "diagnostics")]
        list.ran_indirect(p.pso.as_raw() as usize, &p.name, kind, max, &self.user);
        if kind == MESH {
            self.mesh_scissor(list, true);
        }
        #[cfg(feature = "diagnostics")]
        if let Some(c) = &census {
            crate::draw_census::indirect(list, c.key, &bounded, at, stride, max,
                counter.as_ref().map(|(s, at)| (&s.buffer, s.offset(*at))));
        }
        // SAFETY: an open list with everything set; the scratch buffer and
        // host copies are kept alive by the list, and the signature is cached.
        unsafe {
            list.list.ExecuteIndirect(
                &signature,
                max,
                &bounded,
                at,
                counter.as_ref().map(|(s, _)| &s.buffer),
                counter.as_ref().map_or(0, |(s, at)| s.offset(*at)),
            )
        };
        if kind == MESH {
            self.mesh_scissor(list, false);
        }
        if kind == DISPATCH {
            self.buffers_written();
        } else {
            self.drew(Some(p));
        }
        // The scratch buffer stays readable as arguments: the next draw of
        // the window reads it with no barrier, and the next clamp moves it
        // back (`crate::indirect`).
        if kind == DISPATCH {
            DISPATCHED.fetch_add(1, Ordering::Relaxed);
        } else {
            DRAWN.fetch_add(1, Ordering::Relaxed);
        }
        #[cfg(feature = "diagnostics")]
        if let Some(c) = &mut census {
            c.submitted = true;

        }
        CLAMP_PASSES[0].fetch_add(1, Ordering::Relaxed);
        true
    }
}

/// `DispatchX`: the counts are threads (the console's dispatch initiator bit
/// "use thread dimensions"; DexNom/VIctory bc3cd4b0). Taken for groups, a
/// rehydration stage of the structure builder ran up to 64 times its threads
/// and stored over the structures after its own (runs light-1 to light-9).
const THREAD_DIMENSIONS: u32 = 0x20;

/// `VICTORY_THREAD_DIMENSIONS=0`: such counts are taken for groups, as before.
fn thread_dimensions() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_THREAD_DIMENSIONS").is_none_or(|v| v != "0"))
}

/// The groups of `size` threads that hold `threads`.
fn dispatch_groups(threads: [u32; 3], size: [u32; 3]) -> [u32; 3] {
    std::array::from_fn(|i| threads[i].div_ceil(size[i]))
}

/// `VICTORY_THREAD_LIMITS=0`: keep the residual whole-group dispatches as before
/// (on by default, with `VICTORY_BVH_BUILDER=1` only).
fn thread_limits_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_THREAD_LIMITS").is_none_or(|v| v != "0"))
}

/// Whether any dimension ends in a partial group (sizes are nonzero compute metadata).
fn cut_short(threads: [u32; 3], size: [u32; 3]) -> bool {
    (0..3).any(|d| !threads[d].is_multiple_of(size[d]))
}

/// Where a compute pipeline's user data has a word the host computes: the
/// root parameter and the dword in it.
fn compute_word(p: &HostPipeline, kind: u32) -> Option<(u32, u32)> {
    let stage = p.stages.first().filter(|_| p.compute)?;
    let (param, _) = stage.user_data?;
    let word = stage.translated().host.user_data.iter().find(|u| u.root == RootType::Other(kind))?;
    Some((param, word.index))
}

#[cfg(test)]
mod thread_tests {
    use super::*;

    #[test]
    fn thread_counts_cut_only_partial_groups() {
        assert!(cut_short([6, 1, 1], [64, 1, 1]));
        assert!(cut_short([32, 1, 1], [64, 1, 1]));
        assert!(cut_short([45, 1, 1], [64, 1, 1]));
        assert!(cut_short([97, 1, 1], [64, 1, 1]));
        assert!(cut_short([64, 5, 8], [64, 4, 4]));
        assert!(cut_short([64, 4, 9], [64, 4, 4]));
        assert!(!cut_short([128, 8, 12], [64, 4, 4]));
        assert!(!cut_short([0, 0, 0], [64, 4, 4]));
        assert!(!cut_short([u32::MAX, 1, 1], [1, 1, 1]));
    }

    #[test]
    fn thread_limit_host_words_default_to_unlimited_and_cover_each_dimension() {
        let mut state = State::default();
        let limit = |s: &State, d| s.host_word(true, victory_shader::emit::USER_THREAD_LIMIT, 0, d, None);
        assert_eq!(limit(&state, 0), u32::MAX);
        state.limits = Some([97, 5, 9]);
        assert_eq!((limit(&state, 0), limit(&state, 1), limit(&state, 2)), (97, 5, 9));
        assert_eq!(limit(&state, 3), 9);
        state.compute = vec![Root::View(0x1234_5678_9ABC_DEF0)];
        assert_eq!(state.host_word(true, victory_shader::emit::USER_ROOT_ADDRESS, 0, 0, None), 0x9ABC_DEF0);
        assert_eq!(state.host_word(true, victory_shader::emit::USER_ROOT_ADDRESS + 1, 0, 0, None), 0x1234_5678);
        state.limits = None;
        assert_eq!(limit(&state, 1), u32::MAX);
    }

    #[test]
    fn threads_are_counted_in_the_programs_groups() {
        assert_eq!(dispatch_groups([8847, 1, 1], [64, 1, 1]), [139, 1, 1]);
        assert_eq!(dispatch_groups([74, 1, 1], [64, 1, 1]), [2, 1, 1]);
        assert_eq!(dispatch_groups([32, 1, 1], [32, 1, 1]), [1, 1, 1]);
        assert_eq!(dispatch_groups([0, 12, 9], [64, 4, 4]), [0, 3, 3]);
    }
}

/// The host command signature for one argument of `kind` with records
/// `stride` bytes apart (no root arguments, so no root signature), made
/// once.
fn host_signature(kind: u32, stride: u32) -> Option<ID3D12CommandSignature> {
    static MADE: std::sync::Mutex<Vec<((u32, u32), ID3D12CommandSignature)>> =
        std::sync::Mutex::new(Vec::new());
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, s)) = made.iter().find(|(k, _)| *k == (kind, stride)) {
        return Some(s.clone());
    }
    let argument = D3D12_INDIRECT_ARGUMENT_DESC {
        Type: D3D12_INDIRECT_ARGUMENT_TYPE(kind as i32),
        ..Default::default()
    };
    let desc = D3D12_COMMAND_SIGNATURE_DESC {
        ByteStride: stride,
        NumArgumentDescs: 1,
        pArgumentDescs: &argument,
        NodeMask: 0,
    };
    let mut signature: Option<ID3D12CommandSignature> = None;
    // SAFETY: a description of one argument; no root arguments.
    let result = unsafe {
        crate::host::host()?.device.CreateCommandSignature(
            &desc,
            None::<&ID3D12RootSignature>,
            &mut signature,
        )
    };
    if let Err(e) = result {
        once!(error = %e, kind, stride, "host command signature refused");
        return None;
    }
    let signature = signature?;
    made.push(((kind, stride), signature.clone()));
    Some(signature)
}

/// Gets what a shader reads or writes through a view ready: buffer data
/// copied, textures moved to the state they need.
pub(crate) fn view_kind(view: &View) -> Option<ResourceType> {
    match view {
        View::Shader(..) | View::Placed(false, ..) => Some(ResourceType::Srv),
        View::Unordered(..) | View::Placed(true, ..) => Some(ResourceType::Uav),
        _ => None,
    }
}

/// LOCAL (fxceless a35c557393): the format of a host view of `texture`
/// whose description names `described`: that one, else the texture's own
/// (what the host gives a view without a format); 0 if neither is known.
fn bound_format(texture: Option<&ID3D12Resource>, described: Option<DXGI_FORMAT>) -> u32 {
    match (described, texture) {
        (Some(format), _) if format.0 != 0 => format.0 as u32,
        // SAFETY: a live texture.
        (_, Some(texture)) => unsafe { texture.GetDesc() }.Format.0 as u32,
        _ => 0,
    }
}

/// The host state a depth view needs of its texture: the read state if the
/// view writes no plane the format has (the title's read-only flags), else
/// the write state.
/// shortcut: whole textures have one state, so a view that writes one of
/// two planes counts as writing.
fn depth_state(texture: &ID3D12Resource, desc: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>) -> u32 {
    // D16_UNORM and D32_FLOAT: depth formats without a stencil plane.
    const ONE_PLANE: [i32; 2] = [55, 40];
    let Some(desc) = desc else {
        return DEPTH_WRITE;
    };
    let format = if desc.Format.0 == 0 {
        // SAFETY: a live texture; a view without a format has its own.
        unsafe { texture.GetDesc() }.Format.0
    } else {
        desc.Format.0
    };
    let mut needed = D3D12_DSV_FLAG_READ_ONLY_DEPTH.0;
    if !ONE_PLANE.contains(&format) {
        needed |= D3D12_DSV_FLAG_READ_ONLY_STENCIL.0;
    }
    if desc.Flags.0 & needed == needed {
        DEPTH_READ
    } else {
        DEPTH_WRITE
    }
}

/// A few things, up to `N` of them without memory of the heap: what a draw's
/// tables are gone through with, some six lists a stage.
pub(crate) struct Few<T, const N: usize> {
    few: [T; N],
    len: usize,
    /// All of them, if they are more.
    many: Vec<T>,
}

impl<T: Copy + Default, const N: usize> Default for Few<T, N> {
    fn default() -> Self {
        Few { few: [T::default(); N], len: 0, many: Vec::new() }
    }
}

impl<T: Copy, const N: usize> Few<T, N> {
    fn push(&mut self, what: T) {
        if self.many.is_empty() && self.len < N {
            self.few[self.len] = what;
            self.len += 1;
        } else {
            if self.many.is_empty() {
                self.many.extend_from_slice(&self.few);
            }
            self.many.push(what);
        }
    }
}

impl<T, const N: usize> std::ops::Deref for Few<T, N> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        if self.many.is_empty() { &self.few[..self.len] } else { &self.many }
    }
}

impl<T, const N: usize> std::ops::DerefMut for Few<T, N> {
    fn deref_mut(&mut self) -> &mut [T] {
        if self.many.is_empty() { &mut self.few[..self.len] } else { &mut self.many }
    }
}

struct RawCbvRoot {
    epoch: u64,
    gpu: u64,
    index: Option<u32>,
    shadow: Option<std::sync::Arc<crate::shadow::Shadow>>,
    len: u64,
}

/// A table made afresh in dynamic slots, in a list ([`State::tables`]).
struct FreshTable {
    first: u32,
    /// The list's epoch ([`HostList::epoch`]) at which all its entries that
    /// these readers (a stage's list of what it reads, whether it stores, the
    /// tested depth target) read were brought up to date, and whether that read the
    /// tested depth target.
    epoch: u64,
    ready: Vec<((usize, usize, bool, usize), bool)>,
    raw_cbvs: Vec<(std::sync::Arc<crate::shadow::Shadow>, u64, u32)>,
    raw_cbv_bindings: u32,
}

/// Whether a table a list reads again, with nothing changed in the list
/// since, is left as it is (`VICTORY_READY_ONCE=0`: every entry is gone
/// through again at every draw).
fn ready_once() -> bool {
    crate::toggled!("VICTORY_READY_ONCE")
}

/// A hash of records' words: 64 bits, two multiplications a record. (The
/// standard library's took 3 % of the recording threads' time.)
#[derive(Default)]
struct RecordHash(u64);

impl RecordHash {
    fn add(&mut self, [a, b, c]: [u32; 3]) {
        let fold = |x: u64, y: u64| {
            let p = u128::from(x) * u128::from(y);
            p as u64 ^ (p >> 64) as u64
        };
        let words = u64::from(a) << 32 | u64::from(b);
        let first = fold(self.0 ^ words ^ 0x2d35_8dcc_aa6c_78a5, 0x8bb8_4b93_962e_acc9 ^ u64::from(c));
        self.0 = fold(first ^ 0x4b33_a62e_d433_d4a3, 0x4d5a_2da5_1de1_aa47 ^ self.0.rotate_left(23)) ^ first;
    }
}

/// Since the last frame line, microseconds (even places) and times (odd
/// ones) of parts of the texture side of the heap pass: 0 how much of a
/// texture's memory is mapped, 1 its slot's view made, 2 whether it is as it
/// was, 3 its upload recorded (host texture, staging, detile); and, wherever
/// asked: 4 staging from the pool, 5 staging buffers made anew. (Diagnostics
/// of iLucasRT/VInAMD's texture pass, to find the open world's dips.)
pub(crate) static TEX_PARTS: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];

/// Adds the time it lives to a part of [`TEX_PARTS`].
pub(crate) struct TexPart(usize, std::time::Instant);

impl TexPart {
    pub(crate) fn new(part: usize) -> Self {
        Self(part, std::time::Instant::now())
    }
}

impl Drop for TexPart {
    fn drop(&mut self) {
        TEX_PARTS[2 * self.0].fetch_add(self.1.elapsed().as_micros() as u64, Ordering::Relaxed);
        TEX_PARTS[2 * self.0 + 1].fetch_add(1, Ordering::Relaxed);
    }
}

fn readable(list: &HostList, kind: ResourceType, view: &View) {
    readable_seen(list, kind, view, None);
}

/// A full read unless this list has already made the texture readable
/// under the same state stamp and host-copy replacement generation.
fn readable_seen(list: &HostList, kind: ResourceType, view: &View, seen: Option<&mut Seen>) {
    const UNORDERED_ACCESS: u32 = 0x8;
    let placed = crate::descriptor::host::placed_texture(view);
    let view = placed.as_ref().unwrap_or(view);
    // Of a texture the title placed, the levels the view shows.
    let first = match (&placed, view) {
        (Some(_), View::Shader(_, Some(desc))) => crate::resource::first_mip(desc),
        _ => 0,
    };
    // Exclude any texture filled with the ambient stand-in if such a fill is added here.
    let key = match (view, kind, &seen) {
        (View::Shader(resource, _), ResourceType::Srv, Some(_))
            if crate::resource::buffer_bytes(*resource as This).is_none() =>
        {
            Some((*resource, first))
        }
        _ => None,
    };
    // Sample before the host lookup: replacement during the full read
    // must leave the new note stale, rather than validate an old copy.
    let mut seen = seen.zip(key).map(|(seen, key)| {
        (seen, key, crate::resource::COPIES_REPLACED.load(Ordering::Relaxed))
    });
    if let Some((seen, key, replaced)) = &mut seen {
        if seen.has(list.states_stamp(), *replaced, *key)
            && TESTED_DEPTH.get().0 != key.0
            && crate::resource::alias_of(key.0 as This).is_none()
        {
            seen.hits += 1;
            return;
        }
        seen.misses += 1;
    }
    // Buffer views read title memory: their range is copied at submission;
    // what shaders write through unordered access goes back to it after.
    if let Some((shadow, address, len)) = crate::descriptor::host::buffer_copy(view) {
        shadow.refresh(list, address, len);
        if kind == ResourceType::Uav {
            // A shader that cannot store to buffers leaves the range as
            // the title has it: nothing to find afterwards.
            if STORES.get() || !write_skip() {
                #[cfg(feature = "diagnostics")]
                crate::host::wide_write(address, len, 0);
                shadow.gpu_writes(list, address, len);
            } else {
                #[cfg(feature = "diagnostics")]
                {
                    crate::copystat::add(crate::copystat::C::GpuWritesLeftOut, 1);
                    crate::copystat::add(crate::copystat::C::GpuWritesLeftOutBytes, len);
                }
            }
        }
    }
    match (view, kind) {
        (View::Shader(resource, _), ResourceType::Srv) => {
            // A view the title placed, in another format, in the memory of
            // a texture the host writes: that texture's texels, copied on
            // the host (title memory does not have them).
            let aliased = crate::resource::alias_of(*resource as This)
                .is_some_and(|source| crate::texture::alias(list, *resource as This, source));
            let side = crate::resource::host_side(*resource as This);
            if let Some((copy, twin)) = &side {
                if !aliased && copy.flags() & 0x7 == 0 {
                    // A texture the title writes: no target, depth or unordered access.
                    crate::texture::upload_from(list, *resource as This, first);
                }
                // A depth texture shaders also write: what they wrote, first.
                if twin.is_some() {
                    list.twin_use(*resource as This, false, false);
                }
            }
            // The depth target the draw only tests is read in both ways at
            // once: both read states, which its preparation asks for too.
            let (tested, _) = TESTED_DEPTH.get();
            let state = if tested != 0 && tested == *resource {
                TESTED_DEPTH.set((tested, true));
                DEPTH_READ | SHADER_RESOURCE
            } else {
                SHADER_RESOURCE
            };
            let Some((copy, twin)) = side else { return };
            crate::list::ensure_state_of(list, &copy, state);
            if let Some((seen, key, replaced)) = seen
                && !aliased
                && twin.is_none()
                && state == SHADER_RESOURCE
                && crate::host::legal_for(copy.flags(), state) == SHADER_RESOURCE
            {
                seen.add(list.states_stamp(), replaced, key);
            }
            #[cfg(feature = "diagnostics")]
            if tracing::enabled!(tracing::Level::DEBUG) {
                // SAFETY: a live resource.
                let d = unsafe { copy.texture.GetDesc() };
                if d.Flags.0 & 7 == 0 {
                    tracing::debug!(
                        resource = format_args!("{resource:#x}"),
                        ?d,
                        "a shader reads a texture the title fills"
                    );
                }
            }
        }
        (View::Unordered(resource, _, _), ResourceType::Uav) => {
            #[cfg(feature = "diagnostics")]
            crate::capture::note_target(*resource as This);
            // Some compute-written textures are also read by the title CPU.
            list.texture_written(*resource as This);
            // Unordered access to a depth texture is its colour twin's.
            if !list.twin_use(*resource as This, true, true) {
                crate::list::ensure_state(list, *resource as This, UNORDERED_ACCESS);
            }
        }
        _ => {}
    }
}

/// The pixel shaders whose draws get their slots listed
/// ([`State::slots_text`]): `VICTORY_LIST_SLOTS`, hash prefixes separated
/// by commas. None by default.
#[cfg(feature = "diagnostics")]
fn list_slots() -> &'static [String] {
    static LIST: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    LIST.get_or_init(|| {
        std::env::var("VICTORY_LIST_SLOTS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    })
}

/// A fingerprint of the 4 KiB of title memory at `at` (FNV-1a, 64 bits; of
/// 4 KiB of zeros it is always the same value, which `slots.py` knows), or
/// "unreadable".
#[cfg(feature = "diagnostics")]
fn print_4k(at: u64) -> String {
    let mut bytes = [0u8; 4096];
    if at == 0 || !crate::host::read_into(at as *const u8, &mut bytes) {
        return "unreadable".into();
    }
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for b in bytes {
        hash = (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The `bytes` of title memory at `at`: how many are mapped, and the
/// fingerprints of the first and the last 4 KiB (a texture's smallest
/// levels lie first, its largest last).
#[cfg(feature = "diagnostics")]
fn memory_state(at: u64, bytes: u64) -> String {
    let mapped = crate::texture::mapped_bytes(at as *const u8, bytes as usize);
    let last = at + bytes.saturating_sub(4096);
    format!("memory={at:#x} mapped={mapped}/{bytes} first4k={} last4k={}", print_4k(at), print_4k(last))
}

/// Title texture `this` for the frame listing: its size, whether it has a
/// host copy (not made here), its staging buffer's state, whether the host
/// copied into it, and its memory ([`memory_state`]).
#[cfg(feature = "diagnostics")]
fn texture_state(this: This) -> String {
    let Some((at, desc)) = crate::resource::texture_memory(this) else {
        return "not a texture".into();
    };
    // SAFETY: 56 bytes in the description's layout.
    let words = unsafe { std::ptr::from_ref(&desc).cast::<[u32; 14]>().read_unaligned() };
    let bytes = crate::resource::placed_bytes(&words).unwrap_or(0);
    let staged = match crate::texture::staged_state(this) {
        Some((uploaded, dirty)) => format!("staged=yes uploaded={uploaded} dirty={dirty}"),
        None => "staged=no".into(),
    };
    format!(
        "{}x{} f{} levels={} host_copy={} {staged} host_written={} title_fills={} {}",
        u64::from(words[4]) | u64::from(words[5]) << 32,
        words[6],
        words[8],
        words[7] >> 16,
        crate::resource::host_made(this).is_some(),
        crate::texture::host_wrote(this as usize),
        crate::resource::title_fills(this),
        memory_state(at as u64, bytes)
    )
}

/// A view of the title's heap for the frame listing: a texture with its
/// state ([`texture_state`]; a placed one that has no resource yet with
/// its memory alone), anything else in a few words.
#[cfg(feature = "diagnostics")]
fn view_state(view: Option<&View>) -> String {
    match view {
        None => "no view".into(),
        Some(View::Placed(false, r, d)) if r[0] != 1 => {
            let address = u64::from(d[10]) | u64::from(d[11]) << 32;
            let state = match crate::resource::texture_at_made(address, r) {
                Some(this) => texture_state(this),
                None => format!(
                    "{}x{} f{} levels={} resource=none {}",
                    u64::from(r[4]) | u64::from(r[5]) << 32,
                    r[6],
                    r[8],
                    r[7] >> 16,
                    memory_state(address, crate::resource::placed_bytes(r).unwrap_or(0))
                ),
            };
            // (Last, so that readers of the older lines still find
            // theirs: the level the view starts at, and how many it shows.)
            format!("placed texture view_format={} {state} view_levels={}+{}", d[0], d[4], d[5] as i32)
        }
        Some(View::Shader(r, d)) if crate::resource::texture_memory(*r as This).is_some() => {
            format!(
                "texture object {r:#x} view_format={} {} view_levels={}",
                d.as_ref().map_or(0, |d| d[0]),
                texture_state(*r as This),
                d.as_ref().map_or("all".to_owned(), |d| format!("{}+{}", d[4], d[5] as i32))
            )
        }
        Some(v) => format!("{v:?}").chars().take(80).collect(),
    }
}

/// A view in a few words (diagnostics builds).
#[cfg(feature = "diagnostics")]
fn describe(view: Option<&View>) -> String {
    let texture = |r: This| {
        crate::resource::host_made(r).map(|t| {
            // SAFETY: a live resource.
            let d = unsafe { t.GetDesc() };
            format!("{}x{} f{} flags {:#x} of {r:?}", d.Width, d.Height, d.Format.0, d.Flags.0)
        })
    };
    match view {
        None => "no view".into(),
        Some(v @ View::Shader(r, _)) => texture(*r as This)
            .unwrap_or_else(|| format!("buffer {:?}", crate::descriptor::host::buffer_range(v))),
        Some(v @ View::Unordered(r, ..)) => match texture(*r as This) {
            Some(t) => format!("uav texture {t}"),
            None => format!(
                "uav resource {r:#x} buffer {:?}",
                crate::descriptor::host::buffer_range(v)
            ),
        },
        Some(View::Placed(u, r, d)) => format!(
            "placed uav={u} dim {} {}x{} f{} layout {:#x} at {:#x}",
            r[0],
            u64::from(r[4]) | u64::from(r[5]) << 32,
            r[6],
            r[8],
            r[11],
            u64::from(d[10]) | u64::from(d[11]) << 32
        ),
        // The first four values, as a colour rectangle's constants are.
        Some(View::Constant(address, size))
            if *size >= 16 && crate::texture::committed(*address as *const u8, 16) =>
        {
            // SAFETY: 16 committed bytes of title memory.
            let v = unsafe { (*address as *const [f32; 4]).read_unaligned() };
            format!("Constant({address:#x}, {size}) {v:?}")
        }
        Some(v) => format!("{v:?}").chars().take(60).collect(),
    }
}

/// The console's own primitive topologies.
const TRIANGLE_FAN: u32 = 6;
const RECTANGLES: u32 = 17;
const LINE_LOOP: u32 = 18;
const QUADS: u32 = 19;
const QUAD_STRIP: u32 = 20;

/// Fixed-function state, straight onto the host list.
pub(crate) fn viewports(list: &HostList, viewports: &[D3D12_VIEWPORT]) {
    // SAFETY: an open list.
    unsafe { list.list.RSSetViewports(viewports) };
}

pub(crate) fn scissors(list: &HostList, rects: &[RECT]) {
    // SAFETY: an open list.
    unsafe { list.list.RSSetScissorRects(rects) };
}

pub(crate) fn blend_factor(list: &HostList, factor: Option<&[f32; 4]>) {
    // SAFETY: an open list.
    unsafe { list.list.OMSetBlendFactor(factor) };
}

pub(crate) fn stencil_ref(list: &HostList, reference: u32) {
    #[cfg(feature = "diagnostics")]
    crate::capture::op(std::ptr::from_ref(list) as usize, || format!("STENCIL REF {reference:#x}"));
    // SAFETY: an open list.
    unsafe { list.list.OMSetStencilRef(reference) };
}

pub(crate) fn depth_bounds(list: &HostList, min: f32, max: f32) {
    #[cfg(feature = "diagnostics")]
    crate::capture::op(std::ptr::from_ref(list) as usize, || {
        format!("DEPTH BOUNDS {min}..{max}")
    });
    if crate::host::host().is_some_and(|h| h.depth_bounds())
        && let Ok(l1) = list.list.cast::<ID3D12GraphicsCommandList1>()
    {
        // SAFETY: an open list on a device that supports depth bounds.
        unsafe { l1.OMSetDepthBounds(min, max) };
    }
}

/// Per-frame texture staging byte budget scaled from the adapter's local VRAM
/// budget (`None` keeps the 192 MiB 12 GiB baseline).
fn staging_budget_per_frame(vram_budget: Option<u64>) -> u64 {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    match vram_budget {
        Some(budget) if budget <= 6 * GIB => 96 * MIB,
        Some(budget) if budget >= 20 * GIB => 384 * MIB,
        Some(budget) if budget > 12 * GIB => 256 * MIB,
        _ => 192 * MIB,
    }
}

#[cfg(test)]
mod tests {
    use super::staging_budget_per_frame;

    #[test]
    fn staging_budget_scales_with_vram_budget() {
        const GIB: u64 = 1 << 30;
        const MIB: u64 = 1 << 20;
        assert_eq!(staging_budget_per_frame(None), 192 * MIB);
        assert_eq!(staging_budget_per_frame(Some(4 * GIB)), 96 * MIB);
        assert_eq!(staging_budget_per_frame(Some(6 * GIB)), 96 * MIB);
        assert_eq!(staging_budget_per_frame(Some(8 * GIB)), 192 * MIB);
        assert_eq!(staging_budget_per_frame(Some(12 * GIB)), 192 * MIB);
        assert_eq!(staging_budget_per_frame(Some(13 * GIB)), 256 * MIB);
        assert_eq!(staging_budget_per_frame(Some(14 * GIB)), 256 * MIB);
        assert_eq!(staging_budget_per_frame(Some(16 * GIB)), 256 * MIB);
        assert_eq!(staging_budget_per_frame(Some(20 * GIB)), 384 * MIB);
        assert_eq!(staging_budget_per_frame(Some(24 * GIB)), 384 * MIB);
        assert_eq!(staging_budget_per_frame(Some(32 * GIB)), 384 * MIB);
    }
}

#[cfg(test)]
mod record_hash_tests {
    use super::{Few, RecordHash};

    #[test]
    fn a_few_things_are_kept_in_order_however_many() {
        for n in 0..10u32 {
            let mut few: Few<u32, 4> = Few::default();
            (0..n).for_each(|i| few.push(n - i));
            assert_eq!(few.to_vec(), (0..n).map(|i| n - i).collect::<Vec<_>>());
            few.sort_unstable();
            assert_eq!(few.to_vec(), (1..=n).collect::<Vec<_>>());
        }
    }

    #[test]
    fn records_that_differ_hash_apart() {
        let of = |records: &[[u32; 3]]| {
            let mut h = RecordHash::default();
            records.iter().for_each(|r| h.add(*r));
            h.0
        };
        let mut seen = std::collections::HashSet::new();
        // One record, one word or two of it different; runs of zeros; order.
        for a in 0..64u32 {
            for b in 0..64u32 {
                for c in [0, 1, 0x8000_0000, u32::MAX] {
                    assert!(seen.insert(of(&[[a, b, c]])));
                    assert!(seen.insert(of(&[[1, 2, 3], [a, b, c]])));
                    assert!(seen.insert(of(&[[a, b, c], [1, 2, 3], [0, 0, 0]])));
                }
            }
        }
        assert!(seen.insert(of(&[])));
        // (One record of zeros is among the above.)
        let zeros: Vec<u64> = (2..100).map(|n| of(&vec![[0; 3]; n])).collect();
        assert!(zeros.iter().all(|h| seen.insert(*h)));
    }
}

#[cfg(test)]
mod bake_source_tests {
    use super::*;

    fn words(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    /// The slots a bake's data names: dwords from 16 on that hold a texture
    /// view, sorted, each once, at most as many as asked; each value is
    /// asked about once, and a buffer's trailing bytes are no dword.
    #[test]
    fn bake_data_names_texture_slots_from_16_on() {
        let mut first = words(&[3, 20, 0x3f80_0000, 17, 20, 15, 40]);
        first.extend([7, 0, 0]);
        let buffers = vec![(0x1000, first), (u64::MAX, words(&[40, 17, 99]))];
        let mut asked = Vec::new();
        let slots = bake_named_slots(&buffers, 16, |v| {
            asked.push(v);
            matches!(v, 17 | 20 | 40)
        });
        assert_eq!(slots, [17, 20, 40]);
        assert_eq!(asked, [20, 0x3f80_0000, 17, 40, 99], "each value once, none below 16");
        assert_eq!(bake_named_slots(&buffers, 2, |v| matches!(v, 17 | 20 | 40)), [17, 20]);
        assert!(bake_named_slots(&[], 16, |_| true).is_empty());
    }

    /// A slot written with a view of a texture the host renders to, before
    /// the texture had a host copy, waits for one (`descriptor::make_waiting`)
    /// and shows nothing; a bake that names it makes it before its draw,
    /// and leaves a made slot as it is. With the switch off it only counts.
    #[test]
    fn a_bake_makes_the_waiting_slot_of_a_texture_the_host_writes() {
        let Some(host_gpu) = crate::host::host() else { return };
        let list = host_gpu.new_list().expect("host list");
        // SAFETY: HeapDesc is repr(C) [kind, count, flags, nodes].
        let desc: crate::descriptor::HeapDesc = unsafe { std::mem::transmute([0u32, 64, 1, 0]) };
        #[repr(C)]
        struct Extended(crate::descriptor::HeapDesc, [u64; 2]);
        let desc = Extended(desc, [0; 2]);
        let iid = crate::object::guid(
            0x8efb471d,
            0x616c,
            0x4f49,
            [0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51],
        );
        let mut heap_obj = std::ptr::null();
        assert_eq!(
            crate::descriptor::create_heap(std::ptr::null(), &desc.0, &iid, &mut heap_obj),
            crate::object::S_OK
        );
        let heap = crate::descriptor::heap(heap_obj);
        let host = heap.host().expect("a host heap");
        // A render target: the host writes it, the texture pass leaves it.
        let target = crate::resource::test_texture(64, 64, 1);
        assert!(crate::resource::host_waits(target), "no host copy before its first use");
        let handle = heap.handle(20).unwrap();
        crate::descriptor::create_srv(std::ptr::null(), target, std::ptr::null(), handle);
        assert!(!host.texture_slot_made_from(20, handle), "waits for the texture's host copy");

        let state = State::default();
        assert_eq!(state.bake_slot(&list, host, 20, handle, false), Some(false), "counted only");
        assert!(!host.texture_slot_made_from(20, handle));
        assert_eq!(state.bake_slot(&list, host, 20, handle, true), Some(true), "made before the draw");
        assert!(host.texture_slot_made_from(20, handle));
        assert_eq!(state.bake_slot(&list, host, 20, handle, true), None, "already made");

        list.close();
        drop(list);
        let release = crate::object::slot::<extern "system" fn(This) -> u32>(heap_obj, 0x10);
        assert_eq!(release(heap_obj), 0);
        crate::object::slot::<extern "system" fn(This) -> u32>(target, 0x10)(target);
    }
}

#[cfg(test)]
mod cbv_tests {
    use super::*;

    #[test]
    fn copied_cbv_tables_avoid_fills_and_refresh_the_retained_copy() {
        const CHILD: &str = "VICTORY_CBV_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "draw::cbv_tests::copied_cbv_tables_avoid_fills_and_refresh_the_retained_copy", "--nocapture"])
                .env(CHILD, "1").env("VICTORY_PORT_CBV", "1")
                .env("VICTORY_PORT_CONSTANTS", "0").env("VICTORY_PORT_CBV_PLACE", "0")
                .env("VICTORY_IN_PLACE", "0").env("VICTORY_RAW_VIEWS", "1")
                .status().unwrap();
            assert!(status.success());
            return;
        }
        assert!(crate::port_cbv::on());
        assert!(!crate::port_cbv::in_place_on());
        let Some(host) = crate::host::host() else {
            eprintln!("no D3D12 device; copied-CBV recording test skipped"); return;
        };
        let mut heap_obj = std::ptr::null();
        let desc = [0u32, 64, 1, 0, 0, 0, 0, 0];
        let iid = ID3D12DescriptorHeap::IID;
        assert_eq!(crate::descriptor::create_heap(std::ptr::null(), desc.as_ptr().cast(), std::ptr::from_ref(&iid).cast(), &mut heap_obj), crate::object::S_OK);
        let heap = crate::descriptor::heap(heap_obj);
        let _host_heap = heap.host().unwrap();
        eprintln!("copied-CBV recording test: raw twin offset {}", victory_shader::emit::raw_views());
        let resource = crate::resource::test_buffer(128 << 10);
        let address = crate::resource::buffer_bytes(resource).unwrap().0 as u64 + 16;
        let words = [address as u32, (address >> 32) as u32, 64, 0];
        crate::descriptor::create_cbv(std::ptr::null(), &words, heap.start);
        let list = host.new_list().unwrap();
        let mut state = State::default();
        state.set_heaps(&[heap_obj]);
        state.set_table(false, 0, heap.start);
        let used = [UsedResource { kind: ResourceType::Cbv, root: RootType::Table, table_offset_dwords: 0,
            lower_bound: 0, stride: 4, dwords: 4, user_data: 0, slot: 0 }];
        let first = state.tables(&list, &used, &[], &[], false);
        assert_eq!(first.len(), 1);
        assert_eq!(list.cbv_test_steps(), (0, 1), "one refresh, no per-CB fill");
        let table = state.fresh_tables.values().next().unwrap();
        let retained = table.raw_cbvs[0].0.clone();
        assert!(!retained.in_place());
        assert_eq!(table.raw_cbvs[0].1, address);
        // A title copy invalidates refresh deduplication; table reuse must
        // refresh its retained source again, not silently keep old bytes.
        let mut bytes = [0u8; 4];
        list.defer_copy(bytes.as_mut_ptr(), bytes.as_ptr(), 0);
        let again = state.tables(&list, &used, &[], &[], false);
        assert_eq!(&*again, &*first);
        assert_eq!(list.cbv_test_steps(), (0, 2));
        let table = state.fresh_tables.values().next().unwrap();
        assert!(std::sync::Arc::ptr_eq(&retained, &table.raw_cbvs[0].0));
        list.close();
        state.tables_done();
        // The list is never submitted and contains no title/game commands.
    }
}

/// What one draw costs the recording thread (`cargo test -p victory-gpu
/// --release --lib draw_cost -- --ignored --nocapture`): a world-like draw,
/// vertex and pixel stage, user data, a root constant buffer, a fresh
/// constant table per stage and a table of eight textures that changes with
/// the material, two vertex buffers and an index buffer; recorded on one
/// thread, then on four at once (the title records on several), and the
/// parts of it alone. Nothing is submitted.
#[cfg(test)]
mod cost {
    use super::*;
    use crate::pipeline::host::Stage;
    use crate::pipeline::{Shader, Translated};
    use std::time::{Duration, Instant};
    use victory_shader::emit::{HostShader, UserData};
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R16_UINT, DXGI_SAMPLE_DESC};
    use windows::core::PCSTR;

    const TEXTURES: u64 = 64;
    /// Tables of eight textures, four apart.
    const MATERIALS: u64 = 14;
    const PER_LIST: u32 = 1_000;
    const DRAWS: u32 = 20_000;
    const VS_CBV: u64 = 100;
    const PS_CBV: u64 = 101;

    struct Scene {
        heap: This,
        start: u64,
        address: u64,
        pipeline: HostPipeline,
        ps_used: Vec<UsedResource>,
    }

    // SAFETY: the scene's title objects live for the test; the host
    // pipeline's objects are free-threaded.
    unsafe impl Sync for Scene {}
    // SAFETY: as above.
    unsafe impl Send for Scene {}

    fn compile(source: &[u8], profile: &std::ffi::CStr) -> Vec<u8> {
        let mut blob: Option<ID3DBlob> = None;
        // SAFETY: live source and profile buffers and an output pointer.
        unsafe {
            D3DCompile(
                source.as_ptr().cast(),
                source.len(),
                PCSTR::null(),
                None,
                None,
                PCSTR(c"main".as_ptr().cast()),
                PCSTR(profile.as_ptr().cast()),
                0,
                0,
                &mut blob,
                None,
            )
        }
        .unwrap();
        let blob = blob.unwrap();
        // SAFETY: the blob owns its bytes.
        unsafe {
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
                .to_vec()
        }
    }

    fn used(kind: ResourceType, slot: u8, entry: u32) -> UsedResource {
        UsedResource {
            kind,
            root: RootType::Table,
            table_offset_dwords: entry * 8,
            lower_bound: 0,
            stride: 0,
            dwords: 8,
            user_data: 0,
            slot,
        }
    }

    fn user(index: u32, slot: u8, root: RootType, dword: u32) -> UserData {
        UserData {
            index,
            slot,
            root,
            dword,
        }
    }

    fn translated(
        stage: victory_shader::HwStage,
        used: Vec<UsedResource>,
        user_data: Vec<UserData>,
        root_cbvs: Vec<u8>,
    ) -> Translated {
        Translated {
            host: HostShader {
                stage,
                dxil: Vec::new(),
                user_data,
                samplers: Vec::new(),
                static_samplers: Vec::new(),
                root_cbvs,
                root_srvs: Vec::new(),
                root_uavs: Vec::new(),
                root_indexed_views: Vec::new(),
                half_views: Vec::new(),
            },
            used,
            stores: false,
            threads: None,
            stores_by_address: false,
            picks: Default::default(),
        }
    }

    /// Host root signature: VS user data (4 dwords), VS root constant
    /// buffer, PS user data (8 dwords).
    fn pipeline(
        host: &crate::host::Host,
        vs_used: Vec<UsedResource>,
        ps_used: Vec<UsedResource>,
    ) -> HostPipeline {
        let constants = |register: u32, dwords: u32| D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: register,
                    RegisterSpace: 0,
                    Num32BitValues: dwords,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        };
        let params = [
            constants(0, 4),
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_CBV,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR {
                        ShaderRegister: 1,
                        RegisterSpace: 0,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            constants(2, 8),
        ];
        let desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: params.len() as u32,
            pParameters: params.as_ptr(),
            NumStaticSamplers: 0,
            pStaticSamplers: std::ptr::null(),
            Flags: D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
        };
        let mut blob: Option<ID3DBlob> = None;
        // SAFETY: a valid description and output pointer.
        unsafe {
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)
        }
        .unwrap();
        let blob = blob.unwrap();
        // SAFETY: the blob owns its bytes; a live device.
        let root: ID3D12RootSignature = unsafe {
            host.device.CreateRootSignature(
                0,
                std::slice::from_raw_parts(
                    blob.GetBufferPointer().cast::<u8>(),
                    blob.GetBufferSize(),
                ),
            )
        }
        .unwrap();
        let vs = compile(
            b"float4 main(uint id : SV_VertexID) : SV_Position { return float4(id, 0, 0, 1); }",
            c"vs_5_1",
        );
        let ps = compile(b"float4 main() : SV_Target { return 1; }", c"ps_5_1");
        let mut pso_desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())),
            VS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: vs.as_ptr().cast(),
                BytecodeLength: vs.len(),
            },
            PS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: ps.as_ptr().cast(),
                BytecodeLength: ps.len(),
            },
            SampleMask: u32::MAX,
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        pso_desc.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
        pso_desc.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
        pso_desc.DepthStencilState.DepthFunc = D3D12_COMPARISON_FUNC_ALWAYS;
        let keep = D3D12_DEPTH_STENCILOP_DESC {
            StencilFailOp: D3D12_STENCIL_OP_KEEP,
            StencilDepthFailOp: D3D12_STENCIL_OP_KEEP,
            StencilPassOp: D3D12_STENCIL_OP_KEEP,
            StencilFunc: D3D12_COMPARISON_FUNC_ALWAYS,
        };
        pso_desc.DepthStencilState.FrontFace = keep;
        pso_desc.DepthStencilState.BackFace = keep;
        for t in &mut pso_desc.BlendState.RenderTarget {
            t.SrcBlend = D3D12_BLEND_ONE;
            t.DestBlend = D3D12_BLEND_ZERO;
            t.BlendOp = D3D12_BLEND_OP_ADD;
            t.SrcBlendAlpha = D3D12_BLEND_ONE;
            t.DestBlendAlpha = D3D12_BLEND_ZERO;
            t.BlendOpAlpha = D3D12_BLEND_OP_ADD;
            t.LogicOp = D3D12_LOGIC_OP_NOOP;
        }
        // SAFETY: a valid description; the bytecode lives across the call.
        let pso: ID3D12PipelineState =
            unsafe { host.device.CreateGraphicsPipelineState(&pso_desc) }.unwrap();
        // SAFETY: the description's reference, taken back.
        unsafe { std::mem::ManuallyDrop::drop(&mut pso_desc.pRootSignature) };
        let vs_t = translated(
            victory_shader::HwStage::Vs,
            vs_used,
            vec![
                user(0, 0, RootType::Table, 0),
                user(1, 1, RootType::Constants, 0),
                user(2, 1, RootType::Constants, 1),
            ],
            vec![2],
        );
        let ps_t = translated(
            victory_shader::HwStage::Ps,
            ps_used,
            vec![
                user(0, 3, RootType::Table, 0),
                user(1, 4, RootType::Table, 0),
                user(2, 5, RootType::Constants, 0),
                user(3, 5, RootType::Constants, 1),
                user(4, 5, RootType::Constants, 2),
            ],
            Vec::new(),
        );
        HostPipeline {
            compute: false,
            mesh: false,
            pso,
            root,
            stages: vec![
                Stage {
                    shader: Shader::with_translation("vertex", b"draw-cost-vs", vs_t),
                    user_data: Some((0, 4)),
                    root_cbvs: vec![(2, 1)],
                    root_srvs: Vec::new(),
                    root_uavs: Vec::new(),
                },
                Stage {
                    shader: Shader::with_translation("pixel", b"draw-cost-ps", ps_t),
                    user_data: Some((2, 8)),
                    root_cbvs: Vec::new(),
                    root_srvs: Vec::new(),
                    root_uavs: Vec::new(),
                },
            ],
            slots: 0b11,
            inputs: Vec::new(),
            rects: false,
            name: "draw-cost".into(),
            state: String::new(),
        }
    }

    fn scene() -> Option<&'static Scene> {
        static SCENE: std::sync::OnceLock<Option<Scene>> = std::sync::OnceLock::new();
        SCENE
            .get_or_init(|| {
                let host = crate::host::host()?;
                let mut heap: This = std::ptr::null();
                let desc = [0u32, 4096, 1, 0, 0, 0, 0, 0];
                let iid = ID3D12DescriptorHeap::IID;
                assert_eq!(
                    crate::descriptor::create_heap(
                        std::ptr::null(),
                        desc.as_ptr().cast(),
                        std::ptr::from_ref(&iid).cast(),
                        &mut heap,
                    ),
                    crate::object::S_OK
                );
                let start = crate::descriptor::heap(heap).start;
                crate::descriptor::heap(heap).host().expect("a host heap");
                for i in 0..TEXTURES {
                    let texture = crate::resource::test_texture(64, 64, 0);
                    crate::descriptor::create_srv(
                        std::ptr::null(),
                        texture,
                        std::ptr::null(),
                        start + i * 32,
                    );
                }
                let buffer = crate::resource::test_buffer(1 << 20);
                let address = crate::resource::buffer_bytes(buffer).unwrap().0 as u64;
                for (slot, at) in [(VS_CBV, 0u64), (PS_CBV, 256)] {
                    let words = [(address + at) as u32, ((address + at) >> 32) as u32, 256, 0];
                    crate::descriptor::create_cbv(std::ptr::null(), &words, start + slot * 32);
                }
                let mut ps_used: Vec<UsedResource> =
                    (0..8).map(|k| used(ResourceType::Srv, 3, k)).collect();
                ps_used.push(used(ResourceType::Cbv, 4, 0));
                let pipeline = pipeline(host, vec![used(ResourceType::Cbv, 0, 0)], ps_used.clone());
                Some(Scene {
                    heap,
                    start,
                    address,
                    pipeline,
                    ps_used,
                })
            })
            .as_ref()
    }

    fn state(s: &Scene, list: &HostList) -> State {
        let mut st = State::default();
        st.set_heaps(&[s.heap]);
        st.set_topology(list, 4);
        st.set_table(false, 0, s.start + VS_CBV * 32);
        st.set_constants(false, 1, &[1, 2], 0);
        st.set_view(false, 2, s.address + 512);
        st.set_table(false, 3, s.start);
        st.set_table(false, 4, s.start + PS_CBV * 32);
        st.set_constants(false, 5, &[5, 6, 7], 0);
        st.set_vertex_buffers(
            0,
            &[
                VertexView {
                    address: s.address + 4096,
                    size: 65536,
                    stride: 32,
                },
                VertexView {
                    address: s.address + 4096 + 65536,
                    size: 65536,
                    stride: 16,
                },
            ],
        );
        st.set_index_buffer(Some(&IndexView {
            address: s.address + 200_000,
            size: 6000,
            format: DXGI_FORMAT_R16_UINT.0 as u32,
        }));
        st
    }

    /// Records `draws` draws in lists of [`PER_LIST`]; the time spent in
    /// the draws alone (not making, closing or setting up lists).
    fn record(s: &Scene, draws: u32, mut each: impl FnMut(&mut State, &HostList, u32)) -> Duration {
        let host = crate::host::host().unwrap();
        let mut spent = Duration::ZERO;
        let mut done = 0;
        while done < draws {
            let list = host.new_list().expect("host list");
            let mut st = state(s, &list);
            let n = PER_LIST.min(draws - done);
            let t = Instant::now();
            for i in 0..n {
                each(&mut st, &list, done + i);
            }
            spent += t.elapsed();
            done += n;
            list.close();
            st.tables_done();
        }
        spent
    }

    fn draw(s: &Scene, st: &mut State, list: &HostList, i: u32) {
        st.set_table(false, 3, s.start + u64::from(i) % MATERIALS * 4 * 32);
        st.set_constants(false, 5, &[i], 0);
        assert!(st.prepare_with(list, &s.pipeline, true));
        // SAFETY: an open list with everything set.
        unsafe { list.list.DrawIndexedInstanced(3, 1, 0, 0, 0) };
    }

    fn ns(spent: Duration, n: u32) -> f64 {
        spent.as_nanos() as f64 / f64::from(n)
    }

    /// Repeated reads are skipped only while both generations stand;
    /// buffers and the tested depth always take the full path.
    #[test]
    fn a_texture_read_again_is_passed_over_while_the_lists_states_stand() {
        let Some(s) = scene() else { return };
        let host = crate::host::host().unwrap();
        let list = host.new_list().expect("host list");
        let mut seen = Seen::default();
        let view = crate::descriptor::view(s.start + 5 * 32).unwrap();
        let View::Shader(texture, _) = view else { panic!("{view:?}") };
        let read = |seen: &mut Seen| {
            let before = seen.hits;
            readable_seen(&list, ResourceType::Srv, &view, Some(seen));
            seen.hits > before
        };
        let passed_over = |seen: &mut Seen| {
            // Other tests can release host copies concurrently. Each such
            // miss is required, so retry only when the generation changed.
            for _ in 0..1_000 {
                let (stamp, replaced, resource, first) = seen.slots[Seen::at((texture, 0))];
                assert_eq!((stamp, resource, first), (list.states_stamp(), texture, 0));
                if read(seen) {
                    return;
                }
                assert_ne!(crate::resource::COPIES_REPLACED.load(Ordering::Relaxed), replaced,
                    "a valid note must be passed over");
            }
            panic!("host copies kept changing through 1,000 reads");
        };
        let stamp = list.states_stamp();
        let epoch = list.epoch();
        assert!(!read(&mut seen), "the first read is in full");
        assert_eq!(list.states_stamp(), stamp, "a vacant insert leaves the stamp");
        assert_ne!(list.epoch(), epoch, "a vacant insert still changes the epoch");
        passed_over(&mut seen);
        // A direct-map collision is allowed to evict the first note.
        let other = (0..TEXTURES)
            .filter_map(|i| crate::descriptor::view(s.start + i * 32))
            .find(|view| matches!(view, View::Shader(resource, _)
                if Seen::at((*resource, 0)) != Seen::at((texture, 0))))
            .expect("two textures in distinct Seen slots");
        readable_seen(&list, ResourceType::Srv, &other, Some(&mut seen));
        assert_eq!(list.states_stamp(), stamp, "another first read leaves the stamp");
        passed_over(&mut seen);

        // Use a legal copy state even for a texture without target flags.
        const COPY_DEST: u32 = 0x400;
        crate::list::ensure_state(&list, texture as This, COPY_DEST);
        assert_ne!(list.states_stamp(), stamp, "leaving a read state changes the stamp");
        let stamp = list.states_stamp();
        assert!(!read(&mut seen), "the changed stamp invalidates the note");
        assert_eq!(list.states_stamp(), stamp, "moving into a read state leaves the stamp");
        let epoch = list.epoch();
        crate::list::ensure_state(&list, texture as This, SHADER_RESOURCE);
        assert_eq!(list.states_stamp(), stamp, "already readable");
        assert_eq!(list.epoch(), epoch, "an unchanged state leaves the epoch");
        passed_over(&mut seen);

        crate::resource::COPIES_REPLACED.fetch_add(1, Ordering::Relaxed);
        let misses = seen.misses;
        assert!(!read(&mut seen), "a replaced host copy invalidates the note");
        assert_eq!(seen.misses, misses + 1);
        passed_over(&mut seen);

        let tested = TESTED_DEPTH.get();
        TESTED_DEPTH.set((texture, false));
        assert!(!read(&mut seen), "the tested depth is not passed over");
        assert_eq!(TESTED_DEPTH.get(), (texture, true));
        TESTED_DEPTH.set(tested);
        let resource = crate::resource::test_buffer(4096) as usize;
        let buffer = View::Shader(resource, None);
        assert!(crate::resource::host_side(resource as This).is_none());
        for _ in 0..2 {
            let before = (seen.hits, seen.misses);
            TESTED_DEPTH.set((resource, false));
            readable_seen(&list, ResourceType::Srv, &buffer, Some(&mut seen));
            assert_eq!((seen.hits, seen.misses), before, "buffers bypass Seen");
            assert_eq!(TESTED_DEPTH.get(), (resource, true), "no host copy still tracks depth");
        }
        TESTED_DEPTH.set(tested);
        let stamp = list.states_stamp();
        list.close();
        list.reset();
        assert_ne!(list.states_stamp(), stamp, "reset changes the stamp");
        assert!(!read(&mut seen), "a reset list starts afresh");
        list.close();
    }

    /// The least of five runs of `f`, per draw.
    fn best(mut f: impl FnMut() -> Duration) -> f64 {
        (0..5).map(|_| ns(f(), DRAWS)).fold(f64::INFINITY, f64::min)
    }

    #[test]
    #[ignore = "a benchmark"]
    fn draw_cost() {
        let Some(s) = scene() else {
            eprintln!("no host GPU: draw_cost skipped");
            return;
        };
        use victory_core::flip::{DRAW_FAST, Side};
        for (name, side) in [("default", Side::A), ("VICTORY_DRAW_FAST=1", Side::B)] {
            DRAW_FAST.set(side);
            assert_eq!(draw_fast(), side == Side::B);
            benchmark(s, name);
        }
        DRAW_FAST.set(Side::Env);
    }

    fn benchmark(s: &Scene, name: &str) {
        const THREADS: u32 = 4;
        // Warm: host copies, staging buffers, host slots.
        record(s, 2 * PER_LIST, |st, list, i| draw(s, st, list, i));
        println!("{name}:");
        let one = best(|| record(s, DRAWS, |st, list, i| draw(s, st, list, i)));
        println!("  draw, one thread: {one:.0} ns");
        let four = best(|| {
            let spent: Vec<Duration> = std::thread::scope(|scope| {
                let threads: Vec<_> = (0..THREADS)
                    .map(|_| scope.spawn(|| record(s, DRAWS, |st, list, i| draw(s, st, list, i))))
                    .collect();
                threads.into_iter().map(|t| t.join().unwrap()).collect()
            });
            spent.iter().sum::<Duration>() / THREADS
        });
        println!("  draw, {THREADS} threads at once: {four:.0} ns per draw per thread");
        let bind = best(|| {
            record(s, DRAWS, |st, list, i| {
                st.set_table(false, 3, s.start + u64::from(i) % MATERIALS * 4 * 32);
                assert!(st.bind(list, &s.pipeline, false));
            })
        });
        println!("    bind (both stages): {bind:.0} ns");
        let tables = best(|| {
            record(s, DRAWS, |st, list, i| {
                st.set_table(false, 3, s.start + u64::from(i) % MATERIALS * 4 * 32);
                std::hint::black_box(st.tables(list, &s.ps_used, &[], &[], false));
            })
        });
        println!("    pixel stage tables (8 textures, 1 constant table): {tables:.0} ns");
        let read = best(|| {
            record(s, DRAWS, |st, list, i| {
                let index = u64::from(i) % TEXTURES;
                let view = crate::descriptor::view(s.start + index * 32).unwrap();
                st.readable(list, ResourceType::Srv, &view);
            })
        });
        println!("    one texture view's readable: {read:.0} ns");
        let heap = crate::descriptor::heap(s.heap).host().unwrap();
        let mirror = best(|| {
            record(s, DRAWS, |_, _, i| {
                let index = i % TEXTURES as u32;
                std::hint::black_box(heap.mirror(index, s.start + u64::from(index) * 32, true));
            })
        });
        println!("one table entry's mirror: {mirror:.0} ns");
        let vertex = best(|| {
            record(s, DRAWS, |_, list, _| {
                let shadow = crate::shadow::find_any(s.address + 4096, 65536).unwrap();
                shadow.refresh(list, s.address + 4096, 65536);
            })
        });
        println!("one vertex buffer's find + refresh: {vertex:.0} ns");
        // The same on four threads at once (the locks they share).
        let four = |f: &(dyn Fn(&HostList, u32) + Sync)| {
            best(|| {
                let spent: Vec<Duration> = std::thread::scope(|scope| {
                    let threads: Vec<_> = (0..4)
                        .map(|_| scope.spawn(|| record(s, DRAWS, |_, list, i| f(list, i))))
                        .collect();
                    threads.into_iter().map(|t| t.join().unwrap()).collect()
                });
                spent.iter().sum::<Duration>() / 4
            })
        };
        let fourst = |f: &(dyn Fn(&mut State, &HostList, u32) + Sync)| {
            best(|| {
                let spent: Vec<Duration> = std::thread::scope(|scope| {
                    let threads: Vec<_> = (0..4)
                        .map(|_| scope.spawn(|| record(s, DRAWS, |st, list, i| f(st, list, i))))
                        .collect();
                    threads.into_iter().map(|t| t.join().unwrap()).collect()
                });
                spent.iter().sum::<Duration>() / 4
            })
        };
        let t4 = fourst(&|st, list, i| {
            st.set_table(false, 3, s.start + u64::from(i) % MATERIALS * 4 * 32);
            std::hint::black_box(st.tables(list, &s.ps_used, &[], &[], false));
        });
        println!("  four threads: ps tables {t4:.0} ns");
        let vs_used = [used(ResourceType::Cbv, 0, 0)];
        let c4 = fourst(&|st, list, _| {
            std::hint::black_box(st.tables(list, &vs_used, &[], &[], false));
        });
        let c1 = best(|| {
            record(s, DRAWS, |st, list, _| {
                std::hint::black_box(st.tables(list, &vs_used, &[], &[], false));
            })
        });
        println!("  cbv table: one {c1:.0} four {c4:.0} ns");
        let r4 = fourst(&|st, list, i| {
            let v = crate::descriptor::view(s.start + u64::from(i) % TEXTURES * 32).unwrap();
            st.readable(list, ResourceType::Srv, &v);
        });
        println!("  four threads: readable {r4:.0} ns");
        let b4 = fourst(&|st, list, i| {
            st.set_table(false, 3, s.start + u64::from(i) % MATERIALS * 4 * 32);
            assert!(st.bind(list, &s.pipeline, false));
        });
        println!("  four threads: bind {b4:.0} ns");
        let mirror4 = four(&|_, i| {
            let index = i % TEXTURES as u32;
            std::hint::black_box(heap.mirror(index, s.start + u64::from(index) * 32, true));
        });
        println!("  on four threads: mirror {mirror4:.0} ns");
        let view4 = four(&|_, i| {
            std::hint::black_box(crate::descriptor::view(
                s.start + u64::from(i) % TEXTURES * 32,
            ));
        });
        println!("  on four threads: descriptor view {view4:.0} ns");
        let vertex4 = four(&|list, _| {
            let shadow = crate::shadow::find_any(s.address + 4096, 65536).unwrap();
            shadow.refresh(list, s.address + 4096, 65536);
        });
        println!("  on four threads: vertex buffer find + refresh {vertex4:.0} ns");
        // The host calls of a draw, for scale.
        let gpu = crate::shadow::find_any(s.address + 4096, 65536)
            .unwrap()
            .gpu(s.address + 4096);
        let views = [D3D12_VERTEX_BUFFER_VIEW {
            BufferLocation: gpu,
            SizeInBytes: 65536,
            StrideInBytes: 32,
        }; 2];
        let calls = best(|| {
            record(s, DRAWS, |_, list, i| {
                // SAFETY: an open list with the root signature set; live views.
                unsafe {
                    list.list.SetGraphicsRootSignature(&s.pipeline.root);
                    list.list
                        .SetGraphicsRoot32BitConstants(2, 1, std::ptr::from_ref(&i).cast(), 0);
                    list.list.IASetVertexBuffers(0, Some(&views));
                }
            })
        });
        println!(
            "three host calls (root signature, root constants, vertex buffers): {calls:.0} ns"
        );
        let calls4 = four(&|list, i| {
            // SAFETY: as above.
            unsafe {
                list.list.SetGraphicsRootSignature(&s.pipeline.root);
                list.list
                    .SetGraphicsRoot32BitConstants(2, 1, std::ptr::from_ref(&i).cast(), 0);
                list.list.IASetVertexBuffers(0, Some(&views));
            }
        });
        println!("  on four threads: {calls4:.0} ns");
    }
}

#[cfg(test)]
mod heap_tex_lean_tests {
    use super::*;

    /// `VICTORY_HEAP_TEX_LEAN`'s time budget is one a frame for every
    /// caller together, and starts afresh with the next frame (next
    /// 452e3af0's test).
    #[test]
    fn the_lean_texture_budget_is_one_a_frame() {
        use std::time::Duration;
        let spent = AtomicU64::new(0);
        assert_eq!(heap_tex_left(&spent, 5, 12), Duration::from_millis(12));
        heap_tex_spend(&spent, 5, 7_000);
        heap_tex_spend(&spent, 5, 4_000);
        assert_eq!(heap_tex_left(&spent, 5, 12), Duration::from_millis(1));
        heap_tex_spend(&spent, 5, 9_000);
        assert_eq!(heap_tex_left(&spent, 5, 12), Duration::ZERO);
        // The next frame has all of it, catching up the larger budget.
        assert_eq!(heap_tex_left(&spent, 6, 12), Duration::from_millis(12));
        heap_tex_spend(&spent, 6, 1_000);
        assert_eq!(heap_tex_left(&spent, 6, 40), Duration::from_millis(39));
        // An old frame's spending is not this frame's.
        assert_eq!(heap_tex_left(&spent, 7, 12), Duration::from_millis(12));
        assert!(with_heap_tex_lean(true, heap_tex_lean));
        assert!(!with_heap_tex_lean(false, heap_tex_lean));
    }

    /// The switch is off unless asked for, and flips in-run.
    #[test]
    fn the_lean_texture_pass_is_off_by_default_and_flips() {
        if std::env::var_os("VICTORY_HEAP_TEX_LEAN").is_some() {
            return;
        }
        assert!(!heap_tex_lean());
        assert!(victory_core::flip::HEAP_TEX_LEAN.on(false) == heap_tex_lean());
    }
}

#[cfg(test)]
mod bake_detection_tests {
    use super::*;

    #[test]
    fn old_bakes_stay_enabled_and_ped_permutations_require_wide() {
        for hash in BAKE_PIXEL_SHADERS {
            assert!(bake_shader_known(hash, false));
            assert!(bake_shader_known(hash, true));
        }
        for hash in BAKE_EXTRA_PIXEL_SHADERS.into_iter().chain(BAKE_GEOMETRY_SHADERS) {
            assert!(!bake_shader_known(hash, false));
            assert!(bake_shader_known(hash, true));
        }
        assert!(!bake_shader_known("unrelated", true));
    }

    #[test]
    fn atlas_catch_all_requires_no_depth_four_targets_and_a_large_square() {
        assert!(wide_bake_shape(0, 4, Some((512, 512))));
        assert!(wide_bake_shape(0, 5, Some((2048, 2048))));
        assert!(!wide_bake_shape(1, 4, Some((512, 512))));
        assert!(!wide_bake_shape(0, 3, Some((512, 512))));
        assert!(!wide_bake_shape(0, 4, Some((256, 256))));
        assert!(!wide_bake_shape(0, 4, Some((1024, 512))));
        assert!(!wide_bake_shape(0, 4, None));
    }
}
