//! Query heaps. A heap of a type the host has (occlusion, timestamps,
//! pipeline statistics) gets a host query heap of its size on first use,
//! which lists record their queries into (`list.rs`); other heaps only
//! remember their description, and resolving them writes stand-in values.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use crate::object::{self, guid, Iid, Object, Table, This, E_INVALIDARG, HRESULT, QUERY_HEAP};
use crate::resource::PAGEABLE_IIDS;

/// Only the answer source changes in-run. Recording begins/ends on both
/// sides keeps active queries valid across flips; existing resolves retain
/// their selected source, including when `thin` translates them later.
pub(crate) fn on() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_ON.with(std::cell::Cell::get) {
        return on;
    }
    static ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    victory_core::flip::HOST_QUERIES
        .on(*ENV.get_or_init(|| crate::switch::on("VICTORY_HOST_QUERIES")))
}

#[cfg(test)]
thread_local! {
    static TEST_ON: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// The source of one whole query result, frozen at resolve recording time.
/// Host addresses are mapped read-back memory kept by the resolving list.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Answer {
    StandIn(u64),
    Timestamp,
    Host(usize),
    HostTimestamp(usize),
    CalibratedTimestamp(u64),
}

impl Answer {
    pub(crate) fn select(kind: u32, measured: Option<usize>) -> Self {
        match (kind, measured) {
            (TIMESTAMP, Some(raw)) => Self::HostTimestamp(raw),
            (_, Some(raw)) => Self::Host(raw),
            (OCCLUSION, None) => Self::StandIn(1 << 20),
            (BINARY_OCCLUSION, None) => Self::StandIn(1),
            (TIMESTAMP, None) => Self::Timestamp,
            (_, None) => Self::StandIn(0),
        }
    }

    /// Called only after the GPU submission has landed (or with stand-ins
    /// when there is no host). Count answers here, not at record time.
    pub(crate) fn write(self, at: *mut u8, bytes: usize, kind: u32) {
        use crate::queue::Written;
        use std::sync::atomic::Ordering::Relaxed;
        let host = matches!(self, Self::Host(_) | Self::CalibratedTimestamp(_));
        COUNTS[if host { 2 } else { 3 }].fetch_add(1, Relaxed);
        for piece in 0..bytes / 8 {
            let value = match self {
                Self::Host(raw) => {
                    // SAFETY: aligned list-owned read-back memory, resolved
                    // before landing; the list stays alive through all writes.
                    let value = unsafe { ((raw + piece * 8) as *const u64).read_volatile() };
                    if piece == 0 && matches!(kind, OCCLUSION | BINARY_OCCLUSION) && value == 0 {
                        COUNTS[4].fetch_add(1, Relaxed);
                    }
                    Written::Value(value)
                }
                Self::StandIn(value) | Self::CalibratedTimestamp(value) if piece == 0 => {
                    Written::Value(value)
                }
                Self::Timestamp | Self::HostTimestamp(_) if piece == 0 => Written::GpuTimestamp,
                _ => Written::Value(0),
            };
            // SAFETY: ResolveQueryData checked the entire destination range.
            value.write(unsafe { at.add(piece * 8) }, 8);
        }
    }
}

// Begun/resolved are title queries recorded, host/stand-in/zero are answers
// delivered after landing. Statistics count once, not once per 8-byte word.
static COUNTS: [std::sync::atomic::AtomicU64; 5] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 5];

pub(crate) fn begun() {
    COUNTS[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn resolved(count: u32) {
    COUNTS[1].fetch_add(u64::from(count), std::sync::atomic::Ordering::Relaxed);
}

#[cfg(windows)]
pub(crate) fn line(frames: f64) {
    let [begun, resolved, host, stand_in, occluded] = COUNTS
        .each_ref()
        .map(|c| c.swap(0, std::sync::atomic::Ordering::Relaxed) as f64 / frames.max(1.0));
    tracing::info!(
        "queries per frame (VICTORY_HOST_QUERIES={}): begun {begun:.1}, resolved {resolved:.1}, answered host {host:.1}, stand-in {stand_in:.1}, occluded (samples == 0) {occluded:.1}",
        u8::from(on())
    );
}

const HEAP_IIDS: [Iid; 4] = [
    guid(
        0x0d9658ae,
        0xed45,
        0x469e,
        [0xa6, 0x1d, 0x97, 0x0e, 0xc5, 0x83, 0xca, 0xb4],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Desc {
    kind: u32,
    count: u32,
    nodes: u32,
}

#[repr(C)]
struct Heap {
    object: Object,
    desc: Desc,
    #[cfg(windows)]
    host: std::sync::OnceLock<Option<HostHeap>>,
}

/// Heap types (`D3D12_QUERY_HEAP_TYPE`) and the query types they hold.
const OCCLUSION_HEAP: u32 = 0;
const TIMESTAMP_HEAP: u32 = 1;
const PIPELINE_STATISTICS_HEAP: u32 = 2;
pub(crate) const OCCLUSION: u32 = 0;
pub(crate) const BINARY_OCCLUSION: u32 = 1;
pub(crate) const TIMESTAMP: u32 = 2;
pub(crate) const PIPELINE_STATISTICS: u32 = 3;

/// The heap type a query type needs, for those the host runs.
fn heap_type(kind: u32) -> Option<u32> {
    match kind {
        OCCLUSION | BINARY_OCCLUSION => Some(OCCLUSION_HEAP),
        TIMESTAMP => Some(TIMESTAMP_HEAP),
        PIPELINE_STATISTICS => Some(PIPELINE_STATISTICS_HEAP),
        _ => None,
    }
}

/// Heaps with more queries than this get no host heap (their resolves keep
/// the stand-in values): titles use thousands, not millions.
const MOST_QUERIES: u32 = 1 << 18;

/// The host query heap behind a title heap.
#[cfg(windows)]
pub(crate) struct HostHeap {
    pub(crate) heap: windows::Win32::Graphics::Direct3D12::ID3D12QueryHeap,
    /// Per query: the type its last begin was ended as in a host list, plus
    /// one (0: not ended since it began, or never run), so a resolve reads
    /// only results the host GPU wrote.
    ended: Vec<std::sync::atomic::AtomicU8>,
}

#[cfg(windows)]
impl HostHeap {
    /// A query of the heap began in a list: no result until it ends.
    pub(crate) fn began(&self, index: u32) {
        self.ended[index as usize].store(0, std::sync::atomic::Ordering::Relaxed);
    }

    /// The query ended as `kind` in a list: the host writes its result.
    pub(crate) fn ended(&self, index: u32, kind: u32) {
        self.ended[index as usize].store(kind as u8 + 1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether the query's last run on the host was of type `kind`.
    pub(crate) fn measured(&self, index: u32, kind: u32) -> bool {
        self.ended[index as usize].load(std::sync::atomic::Ordering::Relaxed) == kind as u8 + 1
    }
}

/// The host heap behind title heap `this` for queries of type `kind` at
/// `[first, first + count)`, made on first use: none for types the host
/// does not run, a heap of another type, indices past the heap's end, or
/// when the host refuses the heap.
#[cfg(windows)]
pub(crate) fn host<'a>(this: This, kind: u32, first: u32, count: u32) -> Option<&'a HostHeap> {
    if this.is_null() {
        return None;
    }
    // SAFETY: the title passes one of our heaps, alive while it uses it.
    let heap = unsafe { &*this.cast::<Heap>() };
    let desc = heap.desc;
    if heap_type(kind) != Some(desc.kind) || first.checked_add(count)? > desc.count {
        return None;
    }
    heap.host
        .get_or_init(|| {
            use windows::Win32::Graphics::Direct3D12::*;
            if desc.count > MOST_QUERIES {
                tracing::warn!(?desc, "query heap too big for the host: stand-in results");
                return None;
            }
            let mut made: Option<ID3D12QueryHeap> = None;
            let host_desc = D3D12_QUERY_HEAP_DESC {
                Type: D3D12_QUERY_HEAP_TYPE(desc.kind as i32),
                Count: desc.count,
                NodeMask: 0,
            };
            // SAFETY: plain object creation.
            if let Err(e) = unsafe {
                crate::host::host()?
                    .device
                    .CreateQueryHeap(&host_desc, &mut made)
            } {
                tracing::warn!(error = %e, ?desc, "no host query heap: stand-in results");
                return None;
            }
            Some(HostHeap {
                heap: made?,
                ended: (0..desc.count).map(|_| Default::default()).collect(),
            })
        })
        .as_ref()
}

/// Device method.
pub(crate) extern "system" fn create(
    _: This,
    desc: *const Desc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(?desc, "query heap");
    let heap = Box::new(Heap {
        object: Object::new(&FUNCTIONS),
        desc,
        #[cfg(windows)]
        host: std::sync::OnceLock::new(),
    });
    object::hand_out(QUERY_HEAP, heap, iid, &HEAP_IIDS, out)
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(
        QUERY_HEAP,
        iid,
        object::is(iid, &HEAP_IIDS).then_some(this),
        out,
    )
}
extern "system" fn release(this: This) -> u32 {
    object::release_boxed::<Heap>(this)
}

/// IUnknown 3, object 4, device child 1.
static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<QUERY_HEAP, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    Table(f)
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{slot, E_NOINTERFACE, E_POINTER, S_FALSE, S_OK};

    #[test]
    fn null_descriptions_are_rejected() {
        let mut heap = std::ptr::null();
        assert_eq!(
            create(std::ptr::null(), std::ptr::null(), &HEAP_IIDS[0], &mut heap),
            E_INVALIDARG
        );
        assert!(heap.is_null());
        // The description is checked first: a probe with no room for the
        // heap fails on it rather than answering S_FALSE.
        assert_eq!(
            create(
                std::ptr::null(),
                std::ptr::null(),
                &HEAP_IIDS[0],
                std::ptr::null_mut()
            ),
            E_INVALIDARG
        );
    }

    #[test]
    fn creation_without_an_out_pointer_only_probes() {
        let desc = Desc {
            kind: 1, // timestamps
            count: 64,
            nodes: 0,
        };
        // A known interface with no out pointer asks whether creation would
        // succeed; the heap is dropped instead of handed out.
        assert_eq!(
            create(std::ptr::null(), &desc, &HEAP_IIDS[0], std::ptr::null_mut()),
            S_FALSE
        );
        // A null interface id is tolerated: no interface, no heap.
        let mut heap = std::ptr::null();
        assert_eq!(
            create(std::ptr::null(), &desc, std::ptr::null(), &mut heap),
            E_NOINTERFACE
        );
        assert!(heap.is_null());
    }

    #[test]
    fn heaps_answer_their_interfaces_and_count_references() {
        let desc = Desc {
            kind: 0, // occlusion
            count: 8,
            nodes: 0,
        };
        let null = std::ptr::null();
        let mut heap = null;
        assert_eq!(create(null, &desc, &HEAP_IIDS[0], &mut heap), S_OK);
        assert!(!heap.is_null());
        let query = slot::<extern "system" fn(This, *const Iid, *mut This) -> HRESULT>(heap, 0x0);
        // Every interface the heap answers to hands out the same object.
        for iid in &HEAP_IIDS {
            let mut out = null;
            assert_eq!(query(heap, iid, &mut out), S_OK);
            assert_eq!(out as usize, heap as usize);
        }
        // An unknown interface writes null behind and reports it missing.
        let unknown = [0u8; 16];
        let mut out = heap;
        assert_eq!(query(heap, &unknown, &mut out), E_NOINTERFACE);
        assert!(out.is_null());
        // A null interface id is tolerated rather than matched.
        let mut out = heap;
        assert_eq!(query(heap, std::ptr::null(), &mut out), E_NOINTERFACE);
        assert!(out.is_null());
        // No room for the answer is a pointer error.
        assert_eq!(query(heap, &unknown, std::ptr::null_mut()), E_POINTER);
        // References: one from creation, four from the queries, one added;
        // each release hands back what is left, the last frees the heap.
        assert_eq!(slot::<extern "system" fn(This) -> u32>(heap, 0x8)(heap), 6);
        let release = slot::<extern "system" fn(This) -> u32>(heap, 0x10);
        for left in [5, 4, 3, 2, 1, 0] {
            assert_eq!(release(heap), left);
        }
    }

    struct TestMode(Option<bool>);
    impl TestMode {
        fn new(on: bool) -> Self {
            Self(TEST_ON.with(|value| value.replace(Some(on))))
        }
    }
    impl Drop for TestMode {
        fn drop(&mut self) {
            TEST_ON.with(|value| value.set(self.0));
        }
    }

    #[test]
    fn recorded_answers_survive_switch_changes_and_last_write_wins() {
        let _queries = TestMode::new(false);
        let samples = [0u64, 4096];
        let at = samples.as_ptr() as usize;
        let off = Answer::select(OCCLUSION, on().then_some(at));
        TEST_ON.with(|v| v.set(Some(true)));
        let hidden = Answer::select(OCCLUSION, on().then_some(at));
        let visible = Answer::select(OCCLUSION, on().then_some(at + 8));
        TEST_ON.with(|v| v.set(Some(false)));
        let mut output = [0xeeu8; 24];
        let dst = output[1..].as_mut_ptr();
        off.write(dst, 8, OCCLUSION);
        assert_eq!(read(dst, 0), 1 << 20);
        hidden.write(dst, 8, OCCLUSION);
        assert_eq!(read(dst, 0), 0);
        visible.write(dst, 8, OCCLUSION);
        assert_eq!(read(dst, 0), 4096);
        off.write(dst, 8, OCCLUSION);
        assert_eq!(read(dst, 0), 1 << 20);
        assert_eq!(output[0], 0xee);
        assert!(output[9..].iter().all(|&b| b == 0xee));
    }

    #[test]
    fn whole_statistics_results_preserve_surrounding_bytes() {
        let stats = [3u64, 1, 3, 0, 0, 0, 0, 4096, 0, 0, 0];
        let mut output = [0xeeu8; 96];
        let dst = output[3..].as_mut_ptr();
        Answer::select(PIPELINE_STATISTICS, Some(stats.as_ptr() as usize)).write(
            dst,
            88,
            PIPELINE_STATISTICS,
        );
        assert_eq!((0..11).map(|i| read(dst, i)).collect::<Vec<_>>(), stats);
        Answer::select(PIPELINE_STATISTICS, None).write(dst, 88, PIPELINE_STATISTICS);
        assert!((0..11).all(|i| read(dst, i) == 0));
        assert!(output[..3].iter().chain(&output[91..]).all(|&b| b == 0xee));
    }

    #[test]
    fn absent_measurements_and_unknown_types_stay_conservative() {
        let mut output = [u64::MAX; 2];
        let dst = output.as_mut_ptr().cast();
        for (kind, expected, bytes) in [
            (OCCLUSION, 1 << 20, 8),
            (BINARY_OCCLUSION, 1, 8),
            (9, 0, 16),
        ] {
            Answer::select(kind, None).write(dst, bytes, kind);
            assert_eq!(output[0], expected);
        }
        assert_eq!(output[1], 0);
        assert_eq!(heap_type(OCCLUSION), Some(OCCLUSION_HEAP));
        assert_eq!(heap_type(BINARY_OCCLUSION), Some(OCCLUSION_HEAP));
        assert_eq!(heap_type(TIMESTAMP), Some(TIMESTAMP_HEAP));
        assert_eq!(
            heap_type(PIPELINE_STATISTICS),
            Some(PIPELINE_STATISTICS_HEAP)
        );
        assert_eq!(heap_type(9), None);
    }

    #[cfg(windows)]
    #[test]
    fn stand_ins_keep_wait_predictions_but_host_results_must_land() {
        use crate::queue::Written;
        let fixed = Written::Query {
            answer: Answer::StandIn(1 << 20),
            kind: OCCLUSION,
        };
        assert_eq!(fixed.known_word(0, 8), Some(1 << 20));
        assert_eq!(fixed.known_word(8, 4), Some(0));
        assert_eq!(fixed.known_word(1, 8), None);
        let measured = Written::Query {
            answer: Answer::Host(0),
            kind: OCCLUSION,
        };
        assert_eq!(measured.known_word(0, 8), None);
        let timestamp = Written::Query {
            answer: Answer::Timestamp,
            kind: TIMESTAMP,
        };
        assert_eq!(timestamp.known_word(0, 8), None);
    }

    #[cfg(windows)]
    fn read_shadow(shadow: &crate::shadow::Shadow, address: u64) -> [u32; 2] {
        let host = crate::host::host().unwrap();
        let list = host.new_list().unwrap();
        let back = host.read_back_buffer(8).unwrap();
        // SAFETY: open list and live buffers, with the copy's COMMON state
        // implicitly promoted to COPY_SOURCE after its earlier submission.
        unsafe {
            list.list.CopyBufferRegion(
                &back,
                0,
                &shadow.buffer,
                shadow.offset_in(address).unwrap(),
                8,
            )
        };
        list.close();
        host.execute(&[&list]);
        let mut data = std::ptr::null_mut();
        // SAFETY: the copy has completed and the mapping contains two words.
        unsafe {
            back.Map(0, None, Some(&mut data)).unwrap();
            let words = data.cast::<[u32; 2]>().read_unaligned();
            back.Unmap(0, None);
            words
        }
    }

    const BEGIN: usize = 0xe0;
    const END: usize = 0xe8;
    const RESOLVE: usize = 0xf0;
    type Mark = extern "system" fn(This, This, u32, u32);
    type Resolve = extern "system" fn(This, This, u32, u32, u32, This, u64);

    fn release(o: This) -> u32 {
        slot::<extern "system" fn(This) -> u32>(o, 0x10)(o)
    }

    fn heap(kind: u32, count: u32) -> This {
        let mut heap = std::ptr::null();
        let desc = Desc {
            kind,
            count,
            nodes: 0,
        };
        assert_eq!(
            create(std::ptr::null(), &desc, &HEAP_IIDS[0], &mut heap),
            S_OK
        );
        heap
    }

    /// A title buffer of `width` bytes in title memory, filled with 0xee.
    fn buffer(width: u64) -> (This, *mut u8) {
        let out = crate::resource::test_buffer(width);
        let (data, size) = crate::resource::buffer_bytes(out).unwrap();
        assert_eq!(size, width);
        // SAFETY: the buffer holds `width` bytes.
        unsafe { data.write_bytes(0xee, width as usize) };
        (out, data)
    }

    /// A title queue, allocator and list.
    fn list() -> (This, This, This) {
        let null = std::ptr::null();
        let queue_iid = guid(
            0x0ec870a6,
            0x5d7e,
            0x4c22,
            [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
        );
        let allocator_iid = guid(
            0x6102dee4,
            0xaf59,
            0x4b09,
            [0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24],
        );
        let list_iid = guid(
            0x5b160d0f,
            0xac1b,
            0x4185,
            [0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55],
        );
        let (mut queue, mut allocator, mut list) = (null, null, null);
        let queue_desc = [0u32; 4];
        assert_eq!(
            crate::queue::create(null, queue_desc.as_ptr().cast(), &queue_iid, &mut queue),
            S_OK
        );
        assert_eq!(
            crate::list::create_allocator(null, 0, &allocator_iid, &mut allocator),
            S_OK
        );
        assert_eq!(
            crate::list::create_list(null, 0, 0, allocator, null, &list_iid, &mut list),
            S_OK
        );
        (queue, allocator, list)
    }

    /// Closes the list and submits it (run and waited for with a host GPU).
    fn run(queue: This, list: This) {
        assert_eq!(
            slot::<extern "system" fn(This) -> HRESULT>(list, 0x48)(list),
            S_OK
        );
        slot::<extern "system" fn(This, u32, *const This)>(queue, 0x50)(queue, 1, &list);
        #[cfg(windows)]
        if let Some(host) = crate::host::host() {
            // Drain this branch's queued submissions and async landing first.
            host.execute(&[]);
        }
    }

    fn read(data: *mut u8, index: usize) -> u64 {
        // SAFETY: the tests' buffers hold the words they read.
        unsafe { data.cast::<u64>().add(index).read_unaligned() }
    }

    /// The smallest scaffolding for a host draw the title's list records
    /// around (title pipelines need translated console shaders): a
    /// full-screen triangle into a 64x64 target, recorded straight into
    /// the title list's host list.
    #[cfg(windows)]
    struct Triangle {
        root: windows::Win32::Graphics::Direct3D12::ID3D12RootSignature,
        pso: windows::Win32::Graphics::Direct3D12::ID3D12PipelineState,
        target: windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    }

    #[cfg(windows)]
    impl Triangle {
        const SIZE: u32 = 64;

        fn new() -> Triangle {
            use windows::core::s;
            use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
            use windows::Win32::Graphics::Direct3D::*;
            use windows::Win32::Graphics::Direct3D12::*;
            use windows::Win32::Graphics::Dxgi::Common::*;
            let device = &crate::host::host().unwrap().device;
            let compile = |source: &str, target: windows::core::PCSTR| {
                let mut code: Option<ID3DBlob> = None;
                // SAFETY: the source and names live through the call.
                unsafe {
                    D3DCompile(
                        source.as_ptr().cast(),
                        source.len(),
                        None,
                        None,
                        None,
                        s!("main"),
                        target,
                        0,
                        0,
                        &mut code,
                        None,
                    )
                    .unwrap();
                }
                code.unwrap()
            };
            let vs = compile(
                concat!(
                    "float4 main(uint id : SV_VertexID) : SV_Position {",
                    " float2 uv = float2((id << 1) & 2, id & 2);",
                    " return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1); }",
                ),
                s!("vs_5_0"),
            );
            let ps = compile("float4 main() : SV_Target { return 1; }", s!("ps_5_0"));
            // SAFETY: the blobs' own bytes.
            let bytes = |b: &ID3DBlob| unsafe {
                D3D12_SHADER_BYTECODE {
                    pShaderBytecode: b.GetBufferPointer(),
                    BytecodeLength: b.GetBufferSize(),
                }
            };
            let mut blob: Option<ID3DBlob> = None;
            // SAFETY: plain serialization and creation; the descriptions
            // point at live data.
            unsafe {
                D3D12SerializeRootSignature(
                    &D3D12_ROOT_SIGNATURE_DESC::default(),
                    D3D_ROOT_SIGNATURE_VERSION_1,
                    &mut blob,
                    None,
                )
                .unwrap();
                let blob = blob.unwrap();
                let root: ID3D12RootSignature = device
                    .CreateRootSignature(
                        0,
                        std::slice::from_raw_parts(
                            blob.GetBufferPointer().cast::<u8>(),
                            blob.GetBufferSize(),
                        ),
                    )
                    .unwrap();
                let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    VS: bytes(&vs),
                    PS: bytes(&ps),
                    SampleMask: u32::MAX,
                    RasterizerState: D3D12_RASTERIZER_DESC {
                        FillMode: D3D12_FILL_MODE_SOLID,
                        CullMode: D3D12_CULL_MODE_NONE,
                        DepthClipEnable: true.into(),
                        ..Default::default()
                    },
                    PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                    NumRenderTargets: 1,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    ..Default::default()
                };
                desc.BlendState.RenderTarget[0].RenderTargetWriteMask = 0xf;
                desc.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
                let pso = device.CreateGraphicsPipelineState(&desc).unwrap();
                let mut target: Option<ID3D12Resource> = None;
                device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES {
                            Type: D3D12_HEAP_TYPE_DEFAULT,
                            ..Default::default()
                        },
                        D3D12_HEAP_FLAG_NONE,
                        &D3D12_RESOURCE_DESC {
                            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                            Width: u64::from(Self::SIZE),
                            Height: Self::SIZE,
                            DepthOrArraySize: 1,
                            MipLevels: 1,
                            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                            SampleDesc: DXGI_SAMPLE_DESC {
                                Count: 1,
                                Quality: 0,
                            },
                            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                            ..Default::default()
                        },
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        None,
                        &mut target,
                    )
                    .unwrap();
                Triangle {
                    root,
                    pso,
                    target: target.unwrap(),
                }
            }
        }

        /// Draws the triangle; `scissor` false cuts it to nothing.
        fn draw(&self, list: This, scissor: bool) {
            use windows::Win32::Foundation::RECT;
            use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
            use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;
            let host = crate::host::host().unwrap();
            let list = crate::list::host_list(list).unwrap();
            let rtv = host.rtv(Some(&self.target), None);
            let size = Self::SIZE as i32;
            // Cut away: a rectangle beside the target (the driver here does not
            // always cut everything for an empty one).
            let rect = if scissor {
                RECT {
                    left: 0,
                    top: 0,
                    right: size,
                    bottom: size,
                }
            } else {
                RECT {
                    left: size,
                    top: size,
                    right: size + 1,
                    bottom: size + 1,
                }
            };
            // SAFETY: an open list; our live objects, alive until it ran.
            unsafe {
                let l = &list.list;
                l.OMSetRenderTargets(1, Some(&rtv), false, None);
                l.RSSetViewports(&[D3D12_VIEWPORT {
                    Width: size as f32,
                    Height: size as f32,
                    MaxDepth: 1.0,
                    ..Default::default()
                }]);
                l.RSSetScissorRects(&[rect]);
                l.SetGraphicsRootSignature(&self.root);
                l.SetPipelineState(&self.pso);
                l.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                l.DrawInstanced(3, 1, 0, 0);
            }
        }
    }

    /// Occlusion, binary occlusion and pipeline statistics queries around
    /// host draws: what the host GPU counted reaches the title's buffer at
    /// the resolved offsets once the submission completes.
    #[cfg(windows)]
    #[test]
    #[ignore = "requires explicit host GPU query validation"]
    fn host_queries_count_what_draws_did() {
        let _queries = TestMode::new(true);
        if crate::host::host().is_none() {
            eprintln!("skipped host_queries_count_what_draws_did: no host GPU");
            return;
        }
        let triangle = Triangle::new();
        let (queue, allocator, list) = list();
        let (occlusion, statistics) = (heap(OCCLUSION_HEAP, 8), heap(PIPELINE_STATISTICS_HEAP, 2));
        let (buffer, data) = buffer(512);
        let (begin, end) = (slot::<Mark>(list, BEGIN), slot::<Mark>(list, END));
        let resolve = slot::<Resolve>(list, RESOLVE);
        // Queries 0, 1 see a full-screen triangle; 2, 3 one cut away.
        for (index, kind, scissor) in [
            (0, OCCLUSION, true),
            (1, BINARY_OCCLUSION, true),
            (2, OCCLUSION, false),
            (3, BINARY_OCCLUSION, false),
        ] {
            begin(list, occlusion, kind, index);
            begin(list, occlusion, kind, index); // running already: dropped
            triangle.draw(list, scissor);
            end(list, occlusion, kind, index);
        }
        begin(list, statistics, PIPELINE_STATISTICS, 1);
        triangle.draw(list, true);
        end(list, statistics, PIPELINE_STATISTICS, 1);
        // Left running: the host list ends it at close.
        begin(list, occlusion, OCCLUSION, 7);
        // Results at 8-byte steps from 16, statistics at 128.
        for (index, kind) in [
            (0, OCCLUSION),
            (1, BINARY_OCCLUSION),
            (2, OCCLUSION),
            (3, BINARY_OCCLUSION),
        ] {
            resolve(
                list,
                occlusion,
                kind,
                index,
                1,
                buffer,
                16 + 8 * u64::from(index),
            );
        }
        resolve(list, statistics, PIPELINE_STATISTICS, 1, 1, buffer, 128);
        run(queue, list);

        let pixels = u64::from(Triangle::SIZE * Triangle::SIZE);
        assert_eq!(read(data, 2), pixels, "samples passed");
        assert_eq!(read(data, 3), 1, "visible");
        assert_eq!(read(data, 4), 0, "no samples passed");
        assert_eq!(read(data, 5), 0, "not visible");
        // `D3D12_QUERY_DATA_PIPELINE_STATISTICS`: input vertices and
        // primitives, vertex shader runs, ..., pixel shader runs.
        let stats: Vec<u64> = (16..27).map(|i| read(data, i)).collect();
        assert_eq!((stats[0], stats[1]), (3, 1), "{stats:?}");
        assert!(stats[2] >= 3 && stats[7] >= pixels, "{stats:?}");
        // Around the results the title's bytes stay.
        for word in [0, 1, 6, 15, 27, 63] {
            assert_eq!(read(data, word), 0xeeee_eeee_eeee_eeee, "word {word}");
        }
        for object in [buffer, statistics, occlusion, list, allocator, queue] {
            release(object);
        }
    }

    /// The last resolve to a slot wins in either order. The first slot is
    /// deliberately unaligned in title memory.
    #[cfg(windows)]
    #[test]
    #[ignore = "requires explicit host GPU query validation"]
    fn last_query_resolve_to_a_slot_wins() {
        let _queries = TestMode::new(true);
        if crate::host::host().is_none() {
            eprintln!("skipped last_query_resolve_to_a_slot_wins: no host GPU");
            return;
        }
        let triangle = Triangle::new();
        let (queue, allocator, list) = list();
        let occlusion = heap(OCCLUSION_HEAP, 2);
        let (buffer, data) = buffer(64);
        let resolve = slot::<Resolve>(list, RESOLVE);

        resolve(list, occlusion, OCCLUSION, 0, 1, buffer, 1);
        slot::<Mark>(list, BEGIN)(list, occlusion, OCCLUSION, 0);
        triangle.draw(list, true);
        slot::<Mark>(list, END)(list, occlusion, OCCLUSION, 0);
        resolve(list, occlusion, OCCLUSION, 0, 1, buffer, 1);
        resolve(list, occlusion, OCCLUSION, 0, 1, buffer, 16);
        resolve(list, occlusion, OCCLUSION, 1, 1, buffer, 16);
        run(queue, list);

        // SAFETY: the 64-byte buffer includes the unaligned slot at byte 1.
        let measured = unsafe { read(data.add(1), 0) };
        let stand_in = read(data, 2);
        assert_eq!(measured, u64::from(Triangle::SIZE * Triangle::SIZE));
        assert_eq!(stand_in, 1 << 20);
        eprintln!("last resolve: measured={measured}, stand-in={stand_in}");
        for object in [buffer, occlusion, list, allocator, queue] {
            release(object);
        }
    }

    /// The indirect clamp reads the destination's host copy through a root
    /// view in the same list before the query resolve is recorded; it
    /// writes the clamped records into the list's own argument buffer and
    /// leaves the title's copy as written.
    #[cfg(windows)]
    #[test]
    #[ignore = "requires explicit host GPU query validation"]
    fn query_resolves_after_a_clamp_reads_destination() {
        let _queries = TestMode::new(true);
        let Some(host) = crate::host::host() else {
            eprintln!("skipped query_resolves_after_a_clamp_reads_destination: no host GPU");
            return;
        };
        let triangle = Triangle::new();
        let (queue, allocator, list) = list();
        let occlusion = heap(OCCLUSION_HEAP, 1);
        let (buffer, data) = buffer(64);
        let address = data as u64;
        let shadow = crate::shadow::find(address, 64).unwrap();
        let host_list = crate::list::host_list(list).unwrap();
        shadow.refresh(host_list, address, 64);
        shadow.gpu_writes(host_list, address, 16);
        let _clamped = crate::indirect::bound(
            host_list,
            (&shadow.buffer, shadow.offset_in(address).unwrap()),
            None,
            (0, 16, 1),
        )
        .expect("the clamp ran");
        // This branch keeps clamped scratch in INDIRECT_ARGUMENT until close.

        slot::<Mark>(list, BEGIN)(list, occlusion, OCCLUSION, 0);
        triangle.draw(list, true);
        slot::<Mark>(list, END)(list, occlusion, OCCLUSION, 0);
        slot::<Resolve>(list, RESOLVE)(list, occlusion, OCCLUSION, 0, 1, buffer, 32);
        run(queue, list);

        assert_eq!(
            read(data, 0),
            0xeeee_eeee_eeee_eeee,
            "the clamp leaves the title's records as written"
        );
        let measured = read(data, 4);
        assert_eq!(measured, u64::from(Triangle::SIZE * Triangle::SIZE));
        assert_eq!(read_shadow(&shadow, address + 32), [0xeeee_eeee; 2]);

        // A later submission that reads the buffer refreshes its copy
        // from title memory as usual, picking up the deferred CPU write.
        let reader = host.new_list().unwrap();
        shadow.refresh(&reader, address + 32, 8);
        reader.close();
        host.execute(&[&reader]);
        let refreshed = read_shadow(&shadow, address + 32);
        assert_eq!(refreshed, [measured as u32, 0]);
        eprintln!("resolve after UAV dispatch: measured={measured}, next submission={refreshed:?}");
        for object in [buffer, occlusion, list, allocator, queue] {
            release(object);
        }
    }

    /// Queries land even when there are no declared shader copy-back ranges.
    /// This branch has no upstream defer_missed/shader-copy suppression flag.
    #[cfg(windows)]
    #[test]
    #[ignore = "requires explicit host GPU query validation"]
    fn host_results_go_back_without_shader_copy_back() {
        let _queries = TestMode::new(true);
        if crate::host::host().is_none() {
            eprintln!("skipped host_results_go_back_without_shader_copy_back: no host GPU");
            return;
        }
        let triangle = Triangle::new();
        let (queue, allocator, list) = list();
        let occlusion = heap(OCCLUSION_HEAP, 1);
        let (buffer, data) = buffer(64);
        // No shader writes are declared for copy-back in this list.
        slot::<Mark>(list, BEGIN)(list, occlusion, OCCLUSION, 0);
        triangle.draw(list, true);
        slot::<Mark>(list, END)(list, occlusion, OCCLUSION, 0);
        slot::<Resolve>(list, RESOLVE)(list, occlusion, OCCLUSION, 0, 1, buffer, 8);
        run(queue, list);
        assert_eq!(
            read(data, 1),
            u64::from(Triangle::SIZE * Triangle::SIZE),
            "samples passed"
        );
        for word in [0, 2, 7] {
            assert_eq!(read(data, word), 0xeeee_eeee_eeee_eeee, "word {word}");
        }
        for object in [buffer, occlusion, list, allocator, queue] {
            release(object);
        }
    }

    /// A title draw the host does not run (here: no pipeline bound) inside
    /// an occlusion query leaves it uncounted, so the query keeps its
    /// stand-in result instead of hiding what the draw would have shown.
    /// Statistics keep what the host counted.
    #[cfg(windows)]
    #[test]
    #[ignore = "requires explicit host GPU query validation"]
    fn occlusion_queries_around_draws_not_run_stay_visible() {
        let _queries = TestMode::new(true);
        if crate::host::host().is_none() {
            eprintln!("skipped occlusion_queries_around_draws_not_run_stay_visible: no host GPU");
            return;
        }
        let triangle = Triangle::new();
        let (queue, allocator, list) = list();
        let (occlusion, statistics) = (heap(OCCLUSION_HEAP, 4), heap(PIPELINE_STATISTICS_HEAP, 1));
        let (buffer, data) = buffer(256);
        let (begin, end) = (slot::<Mark>(list, BEGIN), slot::<Mark>(list, END));
        let resolve = slot::<Resolve>(list, RESOLVE);
        // `DrawInstanced` with nothing bound: recorded, not run.
        let title_draw =
            || slot::<extern "system" fn(This, u32, u32, u32, u32)>(list, 0x60)(list, 3, 1, 0, 0);
        // 0, 1: a cut-away host draw and a title draw not run. 2: the
        // cut-away draw alone, begun after the title draw.
        for (index, kind, missed) in [
            (0, OCCLUSION, true),
            (1, BINARY_OCCLUSION, true),
            (2, OCCLUSION, false),
        ] {
            begin(list, occlusion, kind, index);
            triangle.draw(list, false);
            if missed {
                title_draw();
            }
            end(list, occlusion, kind, index);
        }
        begin(list, statistics, PIPELINE_STATISTICS, 0);
        triangle.draw(list, true);
        title_draw();
        end(list, statistics, PIPELINE_STATISTICS, 0);
        resolve(list, occlusion, OCCLUSION, 0, 1, buffer, 0);
        resolve(list, occlusion, BINARY_OCCLUSION, 1, 1, buffer, 8);
        resolve(list, occlusion, OCCLUSION, 2, 1, buffer, 16);
        resolve(list, statistics, PIPELINE_STATISTICS, 0, 1, buffer, 64);
        run(queue, list);

        assert_eq!(read(data, 0), 1 << 20, "stand-in samples");
        assert_eq!(read(data, 1), 1, "stand-in visible");
        assert_eq!(read(data, 2), 0, "measured: nothing passed");
        assert_eq!(
            (read(data, 8), read(data, 9)),
            (3, 1),
            "measured statistics"
        );
        for object in [buffer, statistics, occlusion, list, allocator, queue] {
            release(object);
        }
    }

    /// Host timestamps come out on the title's GPU clock, in order, within
    /// the submission.
    #[cfg(windows)]
    #[test]
    #[ignore = "requires explicit host GPU query validation"]
    fn host_timestamps_are_on_the_title_clock() {
        let _queries = TestMode::new(true);
        if crate::host::host().is_none() {
            eprintln!("skipped host_timestamps_are_on_the_title_clock: no host GPU");
            return;
        }
        let triangle = Triangle::new();
        let (queue, allocator, list) = list();
        let stamps = heap(TIMESTAMP_HEAP, 4);
        let (buffer, data) = buffer(64);
        let (begin, end) = (slot::<Mark>(list, BEGIN), slot::<Mark>(list, END));
        begin(list, stamps, TIMESTAMP, 0); // timestamps only end: dropped
        end(list, stamps, TIMESTAMP, 0);
        for _ in 0..64 {
            triangle.draw(list, true);
        }
        end(list, stamps, TIMESTAMP, 1);
        let resolve = slot::<Resolve>(list, RESOLVE);
        resolve(list, stamps, TIMESTAMP, 2, 1, buffer, 24); // stand-in before measured writes
        resolve(list, stamps, TIMESTAMP, 0, 2, buffer, 8);
        let before = crate::queue::gpu_clock();
        run(queue, list);
        let after = crate::queue::gpu_clock();
        let (first, second) = (read(data, 1), read(data, 2));
        let stand_in = read(data, 3);
        // The calibration is good to microseconds: 1 ms of slack.
        let slack = crate::queue::TIMESTAMP_FREQUENCY / 1000;
        assert!(before.saturating_sub(slack) <= first, "{before} {first}");
        assert!(
            first <= second && second <= stand_in && stand_in <= after,
            "{first} {second} {stand_in} {after}"
        );
        assert_eq!(read(data, 0), 0xeeee_eeee_eeee_eeee);
        for object in [buffer, stamps, list, allocator, queue] {
            release(object);
        }
    }

    /// Queries that never ran on the host, of a heap of another type, past
    /// the heap's end or of types the host lacks keep the stand-in values;
    /// resolves past the buffer write nothing. The same with or without a
    /// host GPU.
    #[test]
    fn queries_not_run_keep_their_stand_in_values() {
        let _queries = TestMode::new(true);
        let (queue, allocator, list) = list();
        let occlusion = heap(OCCLUSION_HEAP, 4);
        let (buffer, data) = buffer(256);
        let resolve = slot::<Resolve>(list, RESOLVE);
        // An end without its begin runs nothing.
        slot::<Mark>(list, END)(list, occlusion, OCCLUSION, 3);
        resolve(list, occlusion, OCCLUSION, 2, 2, buffer, 0);
        resolve(list, occlusion, BINARY_OCCLUSION, 0, 1, buffer, 16);
        resolve(list, occlusion, PIPELINE_STATISTICS, 0, 1, buffer, 32); // heap of another type
        resolve(list, occlusion, OCCLUSION, 3, 2, buffer, 120); // past the heap's end
        resolve(list, occlusion, 9, 0, 1, buffer, 136); // a type the host lacks: 16 bytes
                                                        // Past the buffer's end, and an offset that would wrap.
        resolve(list, occlusion, OCCLUSION, 0, 2, buffer, 248);
        resolve(list, occlusion, OCCLUSION, 0, 2, buffer, u64::MAX - 8);
        run(queue, list);
        assert_eq!((read(data, 0), read(data, 1)), (1 << 20, 1 << 20));
        assert_eq!(read(data, 2), 1);
        assert!((4..15).all(|i| read(data, i) == 0));
        assert_eq!((read(data, 15), read(data, 16)), (1 << 20, 1 << 20));
        assert_eq!((read(data, 17), read(data, 18)), (0, 0));
        for word in [3, 19, 30, 31] {
            assert_eq!(read(data, word), 0xeeee_eeee_eeee_eeee, "word {word}");
        }
        for object in [buffer, occlusion, list, allocator, queue] {
            release(object);
        }
    }
}
