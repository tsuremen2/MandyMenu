//! Thread-count dispatches, ported from fxceless/victory-fork #994 (PiloteCode), f90061d6,
//! with the EXEC/rank tests from 8b7307fc and the root-cost check from f0da24ad.
//! Synthetic programs only: no title DLL. CPU lowering and validation precede hardware checks.

use super::host::{Dispatch, Host, Root};
use super::{HostShader, lower, validator};
use crate::native::{HwStage, NativeProgram, RootType, StageIo};
use crate::{io, resource, structure};

fn validate(shader: &HostShader) {
    match validator::Validator::load(validator::Validator::default_path().as_deref()) {
        Ok(mut v) => v.validate(&mut shader.dxil.clone()).expect("thread-limited DXIL validation"),
        Err(e) => {
            assert!(std::env::var_os("VICTORY_DXIL").is_none(), "configured validator failed: {e}");
            eprintln!("no DXIL validator; validation not run: {e}");
        }
    }
}

fn limit_dimensions(shader: &HostShader) -> Vec<u32> {
    let mut dimensions: Vec<_> = shader.user_data.iter()
        .filter(|u| u.root == RootType::Other(super::USER_THREAD_LIMIT))
        .map(|u| u.dword)
        .collect();
    dimensions.sort_unstable();
    dimensions
}

// The layer's root signature: constants, root CBVs, title views as one-view tables,
// and host views as root descriptors (adapted from f0da24ad).
fn root_cost(h: &HostShader) -> u32 {
    let ours = [super::SLOT_MEMORY, super::SLOT_FAULTS, super::SLOT_PAIR_DEBUG, super::SLOT_STRIDES];
    h.user_data_dwords() + 2 * h.root_cbvs.len() as u32
        + h.root_srvs.iter().chain(&h.root_uavs).map(|&s| {
            if ours.contains(&s) { 2 } else { 1 }
        }).sum::<u32>()
}

#[test]
fn thread_limit_scope_restores_after_nesting_and_panic() {
    assert!(!lower::thread_limits());
    super::with_thread_limits(|| {
        assert!(lower::thread_limits());
        assert!(std::panic::catch_unwind(|| super::with_thread_limits(|| panic!("scope test"))).is_err());
        assert!(lower::thread_limits());
    });
    assert!(!lower::thread_limits());
    assert!(std::panic::catch_unwind(|| super::with_thread_limits(|| panic!("outer scope test"))).is_err());
    assert!(!lower::thread_limits());
}

#[test]
fn numbering_requests_only_the_cuttable_dimension() {
    for wave64 in [false, true] {
        let native = numbering(wave64, 64);
        let plain = lowered_for(&native, false).expect("plain numbering");
        let limited = lowered_for(&native, true).expect("limited numbering");
        assert!(limit_dimensions(&plain).is_empty());
        assert_eq!(limit_dimensions(&limited), [0]);
        assert_eq!(limited.user_data.len(), plain.user_data.len() + 1);
        assert!(root_cost(&limited) <= root_cost(&plain) + 1);
        assert!(root_cost(&limited) <= 64);
        validate(&plain);
        validate(&limited);
    }
}

#[test]
fn thread_limits_cover_all_nonunit_dimensions() {
    for (threads, want) in [([1, 1, 1], vec![]), ([8, 4, 2], vec![0, 1, 2]), ([1, 8, 4], vec![1, 2])] {
        let mut native = numbering(true, 64);
        let StageIo::Cs(cs) = &mut native.io else { unreachable!() };
        cs.threads = threads;
        let limited = lowered_for(&native, true).expect("multidimensional limits");
        assert_eq!(limit_dimensions(&limited), want);
        validate(&limited);
    }
}

#[test]
fn a_thread_limited_wave64_exchange_translates_and_validates() {
    let (shader, lowered) = lowered_mode(&ranking(), true, false, 32).expect("exchange with thread limits");
    assert_eq!(lowered.wave_size, Some(32));
    assert!(lowered.ops.barriers.iter().filter(|&&m| m & 1 != 0).count() > 1);
    assert_eq!(limit_dimensions(&shader), [0]);
    validate(&shader);
}

#[test]
fn a_thread_limited_half_sum_refuses_split_waves_but_validates_on_wave64() {
    let mut words = vec![0x7E0E_02FF, 0x3C00]; // v_mov_b32 v7, 1.0h
    words.extend(super::wave::WAVE_OR_V7_TO_S7.iter().map(|&w| {
        if w >> 25 == 28 { w & 0x01FF_FFFF | 50 << 25 } else { w }
    }));
    words.extend_from_slice(&[0x7E00_0207, 0xE070_0000, 0x8002_0000]);
    let native = super::wave64_tests::native_of(&words, true, 64);
    for paired in [false, true] {
        let result = lowered_mode(&native, true, paired, 32);
        assert!(matches!(result, Err(crate::ShaderError::Unsupported { what, .. })
            if what == lower::LIMITS_INEXACT));
    }
    let (shader, _) = lowered_mode(&native, true, false, 64).expect("partial wave64 half sum");
    validate(&shader);
}

#[test]
fn paired_thread_limits_publish_departure_and_validate() {
    for threads in [[64, 1, 1], [128, 1, 1], [256, 1, 1], [8, 4, 2], [1, 8, 8]] {
        let mut native = ranking();
        let StageIo::Cs(cs) = &mut native.io else { unreachable!() };
        cs.threads = threads;
        let (plain, before) = lowered_mode(&native, false, true, 32).expect("paired plain");
        let (limited, after) = lowered_mode(&native, true, true, 32).expect("paired limits");
        assert_eq!(after.wave_size, Some(32));
        assert_eq!(after.ops.barriers.iter().filter(|&&m| m & 1 != 0).count(), 1);
        assert!(after.ops.volatile_stores >= before.ops.volatile_stores + 3,
            "one liveness publication plus both dead parity words");
        validate(&plain);
        validate(&limited);
    }
}

fn builder(wave64: bool, barrier: bool) -> NativeProgram {
    let mut native = numbering(wave64, 64);
    native.layout[0].user_data = 16;
    native.used[0].user_data = 16;
    // Load the root address from the spilled user-data table, keeping the group id in s2.
    let mut prefix = vec![0x8705_FF01u32, 0xFF, 0xBE84_0300, 0xF404_0002, 0xFA00_0000];
    if barrier {
        prefix.push(0xBF8A_0000);
    }
    native.code = prefix.iter().flat_map(|w| w.to_le_bytes()).chain(native.code).collect();
    assert!(crate::spill::is_spilled(&native));
    native
}

#[test]
fn thread_limits_replace_the_existing_counted_prologue() {
    let native = builder(false, false);
    let plain = lowered_for(&native, false).expect("plain counted builder");
    let limited = lowered_for(&native, true).expect("limited counted builder");
    let counted = RootType::Other(super::USER_DISPATCH_THREADS_X);
    assert!(plain.user_data.iter().any(|u| u.root == counted));
    assert!(limit_dimensions(&plain).is_empty());
    assert!(limited.user_data.iter().all(|u| u.root != counted));
    assert_eq!(limit_dimensions(&limited), [0]);
    validate(&plain);
    validate(&limited);
}

#[test]
fn a_spilled_builder_with_a_group_barrier_accepts_thread_limits() {
    for wave64 in [false, true] {
        let native = builder(wave64, true);
        let p = crate::spill::build(&native).expect("builder IR");
        assert!(p.blocks.iter().flat_map(|b| &b.insts).any(|i| i.name() == "s_barrier"));
        let plain = lowered_for(&native, false).expect("plain builder");
        let limited = lowered_for(&native, true).expect("limited builder");
        assert!(plain.user_data.iter().all(|u| u.root != RootType::Other(super::USER_DISPATCH_THREADS_X)));
        assert!(limited.user_data.iter().all(|u| u.root != RootType::Other(super::USER_DISPATCH_THREADS_X)));
        assert_eq!(limit_dimensions(&limited), [0]);
        assert_eq!(limited.user_data.len(), plain.user_data.len() + 1);
        assert!(root_cost(&limited) <= root_cost(&plain) + 1);
        assert!(root_cost(&limited) <= 64);
        validate(&plain);
        validate(&limited);
    }
}

/// A compute program of `threads` threads a group (a power of two; `wave64`: in console waves
/// of 64 lanes) that stores, at dword `group * threads + thread` of its root UAV (root
/// parameter 0, user data 0 and 1, whose descriptor it builds as the builder's programs do),
/// the thread's index in its group plus 1. The group id arrives in s2, after the address.
fn numbering(wave64: bool, threads: u32) -> NativeProgram {
    use crate::native::{ComputeIo, ResourceType, RootParam, UsedResource};
    let words: Vec<u32> = vec![
        0x8F0C_0002 | (0x80 + threads.trailing_zeros()) << 8, // s_lshl_b32 s12, s2, log2(threads)
        0x8801_FF01,
        0x0001_0000, // s_or_b32 s1, s1, 0x10000 (a stride of 1)
        0xBE82_03C1, // s_mov_b32 s2, -1 (records)
        0xBE83_03FF,
        0x1101_4FAC, // s_mov_b32 s3, 0x11014fac
        0x4A02_000C, // v_add_nc_u32 v1, s12, v0
        0x3404_0282, // v_lshlrev_b32 v2, 2, v1
        0x4A06_0081, // v_add_nc_u32 v3, 1, v0
        0xE070_1000,
        0x8000_0302, // buffer_store_dword v3, v2, s[0:3], 0 offen
        0xBF81_0000, // s_endpgm
    ];
    NativeProgram {
        stage: HwStage::Cs,
        wave64,
        vgprs: 8,
        layout: vec![RootParam {
            root: RootType::Descriptor,
            table_offset_dwords: 0,
            sgprs: 2,
            base_register: 0,
            user_data: 0,
            slot: 0,
        }],
        used: vec![UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Descriptor,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 1,
            dwords: 4,
            user_data: 0,
            slot: 0,
        }],
        // two user SGPRs (the address), then the group id x
        io: StageIo::Cs(ComputeIo {
            rsrc2: 2 << 1 | 1 << 7,
            threads: [threads, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    }
}

/// A console wave64 program of 64 threads a group that reads its wave across the halves: each
/// thread stores, at dwords `2 (group * 64 + thread)` and the next of its root UAV, its rank
/// among the lanes in EXEC (`v_mbcnt`) and their count (`s_bcnt1_i32_b64` of EXEC). On a host
/// of 32-lane waves the two host waves of a console wave exchange both.
fn ranking() -> NativeProgram {
    let mut native = numbering(true, 64);
    let words: Vec<u32> = vec![
        0x8F0C_8602, // s_lshl_b32 s12, s2, 6
        0x8801_FF01,
        0x0001_0000, // s_or_b32 s1, s1, 0x10000
        0xBE82_03C1, // s_mov_b32 s2, -1
        0xBE83_03FF,
        0x1101_4FAC, // s_mov_b32 s3, 0x11014fac
        0xBE84_107E, // s_bcnt1_i32_b64 s4, exec
        0xD765_0001,
        0x0001_007E, // v_mbcnt_lo_u32_b32 v1, exec_lo, 0
        0xD766_0001,
        0x0002_027F, // v_mbcnt_hi_u32_b32 v1, exec_hi, v1
        0x4A04_000C, // v_add_nc_u32 v2, s12, v0
        0x3404_0483, // v_lshlrev_b32 v2, 3, v2
        0x7E06_0204, // v_mov_b32 v3, s4
        0xE070_1000,
        0x8000_0102, // buffer_store_dword v1, v2, s[0:3], 0 offen
        0xE070_1004,
        0x8000_0302, // buffer_store_dword v3, v2, s[0:3], 0 offen offset:4
        0xBF81_0000, // s_endpgm
    ];
    native.code = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    native
}

/// A console wave whose lanes past a dispatch's thread count were never launched counts only
/// the launched ones: its EXEC, and each lane's rank in it. On a host of 32-lane waves the
/// console wave is two host waves that exchange their halves, and in a group cut short at 32
/// lanes or fewer the upper one has no launched thread at all: it gives "no lanes" to every
/// exchange and leaves. Run on the host GPU when it takes waves of 32.
#[test]
fn a_wave_cut_short_by_a_thread_count_counts_its_launched_lanes() {
    run_ranking(false);
}

#[test]
fn a_paired_wave_cut_short_by_a_thread_count_counts_its_launched_lanes() {
    run_ranking(true);
}

fn run_ranking(paired: bool) {
    let native = ranking();
    let (limited, _) = lowered_mode(&native, true, paired, 32).expect("lowered for thread counts");
    if let Ok(mut v) = super::validator::Validator::load(super::validator::Validator::default_path().as_deref()) {
        let mut copy = limited.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }
    let _one = super::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Ok(host) = Host::new(false) else {
        eprintln!("no SM 6.6 device; not run");
        return;
    };
    let (root, pso) = match host.compute_pipeline(&limited) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("the device does not take this program (waves of 32?): {e}; not run");
            return;
        }
    };
    for threads in [6u32, 32, 45, 64 + 33, 128] {
        let mut ud = vec![0u32; limited.user_data_dwords().max(1) as usize];
        for u in &limited.user_data {
            if u.root == RootType::Other(super::USER_THREAD_LIMIT) {
                ud[u.index as usize] = [threads, 1, 1][u.dword.min(2) as usize];
            }
        }
        let out = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![(0, Root::Constants(ud)), (1, Root::UavOut(vec![0; 512]))],
                    views: &[],
                    samplers: &[],
                    groups: [threads.div_ceil(64), 1, 1],
                },
            )
            .unwrap_or_else(|e| panic!("dispatch: {e}"));
        let out = out.into_iter().last().unwrap_or_default();
        let want: Vec<u32> = (0..256u32)
            .flat_map(|i| {
                if i < threads {
                    let group = i / 64;
                    let launched = (threads - group * 64).min(64);
                    [i % 64, launched]
                } else {
                    [0, 0]
                }
            })
            .collect();
        assert_eq!(out[..512], want[..], "{threads} threads");
    }
    eprintln!("ran: the cut-short waves counted their launched lanes");
}

/// `native` lowered for a host of 32-lane waves; `limited`: for dispatches by thread counts
/// ([`lower::with_thread_limits`]).
fn lowered_for(native: &NativeProgram, limited: bool) -> Result<HostShader, crate::ShaderError> {
    lowered_mode(native, limited, false, 32).map(|(s, _)| s)
}

struct Overrides(Option<u32>, Option<bool>);

impl Drop for Overrides {
    fn drop(&mut self) {
        lower::TEST_HOST_WAVE.set(self.0);
        super::TEST_WAVE_PAIRS.set(self.1);
    }
}

fn lowered_mode(
    native: &NativeProgram,
    limited: bool,
    paired: bool,
    host_wave: u32,
) -> Result<(HostShader, lower::Lowered), crate::ShaderError> {
    let p = crate::spill::build(native)?;
    let st = structure::structure(&p)?;
    let res = resource::track(&p, &native.layout, native.stage, Some(&st))?;
    let io = io::raise(&p, native)?;
    let parts = lower::Parts {
        native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    };
    let _restore = Overrides(
        lower::TEST_HOST_WAVE.replace(Some(host_wave)),
        super::TEST_WAVE_PAIRS.replace(Some(paired)),
    );
    let lowered = if limited {
        lower::with_thread_limits(|| lower::lower(&parts))
    } else {
        lower::lower(&parts)
    };
    let lowered = lowered?;
    let shader = HostShader {
        stage: HwStage::Cs,
        dxil: lowered.dxil.clone(),
        user_data: lowered.user_data.clone(),
        samplers: lowered.samplers.clone(),
        static_samplers: Vec::new(),
        root_cbvs: lowered.root_cbvs.clone(),
        root_srvs: lowered.root_srvs.clone(),
        root_uavs: lowered.root_uavs.clone(),
        root_indexed_views: res.root_indexed_views,
        half_views: lowered.half_views.clone(),
    };
    Ok((shader, lowered))
}

/// The console's `DispatchX` with `USE_THREAD_DIMENSIONS` counts threads: the last group is
/// cut short, and no thread past the count runs (the builder rebuilds the levels of its
/// pre-built trees in place, one node per thread, and a thread past a level's nodes would
/// write a node over the next level's input). The host runs whole groups of the program in
/// its form for that, given the count: every thread inside it stores, none past it does. In
/// the plain form the whole last group stores. Run on the host GPU (or on WARP with
/// `VICTORY_WARP=1`: nothing here asks for a wave size).
#[test]
fn a_dispatch_by_thread_counts_runs_no_thread_past_them() {
    let _one = super::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut validator =
        super::validator::Validator::load(super::validator::Validator::default_path().as_deref()).ok();
    let mut shaders = Vec::new();
    for (wave64, group) in [(false, 32u32), (true, 64)] {
        let native = numbering(wave64, group);
        let limited = lowered_for(&native, true).expect("lowered for thread counts");
        let plain = lowered_for(&native, false).expect("lowered");
        assert!(
            limited
                .user_data
                .iter()
                .any(|u| u.root == RootType::Other(super::USER_THREAD_LIMIT)),
            "the counts are read"
        );
        if let Some(v) = validator.as_mut() {
            for s in [&limited, &plain] {
                let mut copy = s.dxil.clone();
                v.validate(&mut copy).expect("DXIL validation failed");
            }
        }
        shaders.push((group, limited, plain));
    }
    let Ok(host) = Host::new(false) else {
        eprintln!("no SM 6.6 device; not run");
        return;
    };
    for (group, limited, plain) in &shaders {
        let group = *group;
        for threads in [6, 32, 45, 97, 2 * group] {
            let groups = threads.div_ceil(group);
            let run = |shader: &HostShader| -> Vec<u32> {
                let (root, pso) = host
                    .compute_pipeline(shader)
                    .unwrap_or_else(|e| panic!("pipeline: {e}"));
                let mut ud = vec![0u32; shader.user_data_dwords().max(1) as usize];
                for u in &shader.user_data {
                    if u.root == RootType::Other(super::USER_THREAD_LIMIT) {
                        ud[u.index as usize] = [threads, 1, 1][u.dword.min(2) as usize];
                    }
                }
                let out = host
                    .dispatch(
                        &root,
                        &pso,
                        &Dispatch {
                            roots: vec![(0, Root::Constants(ud)), (1, Root::UavOut(vec![0; 256]))],
                            views: &[],
                            samplers: &[],
                            groups: [groups, 1, 1],
                        },
                    )
                    .unwrap_or_else(|e| panic!("dispatch: {e}"));
                out.into_iter().last().unwrap_or_default()
            };
            let want: Vec<u32> = (0..256).map(|i| if i < threads { i % group + 1 } else { 0 }).collect();
            let out = run(limited);
            assert_eq!(out[..256], want[..], "{threads} threads in groups of {group}");
            let whole = run(plain);
            let n = threads as usize;
            assert_eq!(whole[..n], want[..n], "the plain form, inside the count");
            if threads % group != 0 {
                assert_ne!(whole[n], 0, "the plain form runs the whole last group");
            }
        }
    }
    eprintln!("ran: no thread past the counts stored");
}
