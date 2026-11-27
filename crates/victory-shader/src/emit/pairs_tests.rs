//! Paired wave64 lowering: structural checks and DXIL validation run before any GPU check.
#![cfg(windows)]

use std::collections::HashSet;

use super::host::{Dispatch, Host, Root, View};
use super::wave64_tests::{lowered, lowered_parts, native_of, program};
use super::{HostShader, TEST_WAVE_PAIRS, lower, validator, wave_pairs};
use crate::native::{NativeProgram, RootType, StageIo};
use crate::{ShaderError, ir};

/// Restore both overrides even if a validation assertion unwinds.
struct Overrides(Option<u32>, Option<bool>);

impl Overrides {
    fn new(pairs: Option<bool>) -> Self {
        Self(
            lower::TEST_HOST_WAVE.replace(Some(32)),
            TEST_WAVE_PAIRS.replace(pairs),
        )
    }
}

impl Drop for Overrides {
    fn drop(&mut self) {
        lower::TEST_HOST_WAVE.set(self.0);
        TEST_WAVE_PAIRS.set(self.1);
    }
}

struct AbsentUpper(bool);

impl AbsentUpper {
    fn new() -> Self {
        Self(lower::TEST_PAIR_UPPER_ABSENT.replace(true))
    }
}

impl Drop for AbsentUpper {
    fn drop(&mut self) {
        lower::TEST_PAIR_UPPER_ABSENT.set(self.0);
    }
}

fn validate(bytes: &[u8]) {
    match validator::Validator::load(validator::Validator::default_path().as_deref()) {
        Ok(mut v) => v
            .validate(&mut bytes.to_vec())
            .expect("paired DXIL validation"),
        Err(e) => {
            assert!(
                std::env::var_os("VICTORY_DXIL").is_none(),
                "configured validator failed to load: {e}"
            );
            eprintln!("no DXIL validator; validation not run: {e}");
        }
    }
}

fn threads(native: &mut NativeProgram, n: u32) {
    let StageIo::Cs(cs) = &mut native.io else {
        panic!("compute")
    };
    cs.threads = [n, 1, 1];
}

fn ir_and_wide(native: &NativeProgram) -> (ir::Program, HashSet<usize>) {
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("IR");
    let wide = p
        .blocks
        .iter()
        .enumerate()
        .filter(|(_, b)| {
            b.insts
                .last()
                .is_some_and(|i| matches!(i.name(), "s_cbranch_execz" | "s_cbranch_execnz"))
        })
        .map(|(b, _)| b)
        .collect();
    (p, wide)
}

fn raw(native: &NativeProgram) -> lower::Lowered {
    let (p, wide) = ir_and_wide(native);
    let (r, _) = lowered_parts(native, &p, &wide, 32).expect("lower");
    validate(&r.dxil);
    r
}

#[test]
fn two_console_waves_only_group_sync_at_wave_base() {
    let _overrides = Overrides::new(Some(true));
    let mut native = program(0xBF88_0000);
    threads(&mut native, 128);
    let r = raw(&native);
    assert_eq!(r.wave_size, Some(32));
    assert_eq!(r.lds_dwords, 1 + 16);
    assert_eq!(r.ops.barriers.iter().filter(|&&m| m & 1 != 0).count(), 1);
    assert!(
        !r.ops.barriers.contains(&8),
        "a value meeting publishes its number and value in one word: no LDS fence"
    );
    assert!(r.ops.volatile_loads > 1, "pair meetings poll");
    assert!(r.ops.volatile_stores > 0, "pair meetings publish");
    TEST_WAVE_PAIRS.set(Some(false));
    let old = raw(&native);
    assert!(
        old.ops.barriers.iter().filter(|&&m| m & 1 != 0).count() > 1,
        "the old form waits for the entire group at each half exchange"
    );
    assert_eq!(old.lds_dwords, 1 + 4);
}

/// `VICTORY_WAVE_PAIRS=1` pairs the wave-wide form only: a program that translates with group
/// barriers keeps them (a paired meeting costs about ten group barriers on the card).
#[test]
fn pairs_on_keep_group_barriers_outside_the_wide_form() {
    let _overrides = Overrides::new(Some(true));
    struct Restore(bool, bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            super::TEST_PAIRS_WIDEN_ONLY.set(self.0);
            super::PAIRS_IN_WIDEN.set(self.1);
        }
    }
    let _restore = Restore(
        super::TEST_PAIRS_WIDEN_ONLY.replace(true),
        super::PAIRS_IN_WIDEN.replace(false),
    );
    let mut native = program(0xBF88_0000);
    threads(&mut native, 128);
    let outside = raw(&native);
    assert_eq!(outside.lds_dwords, 1 + 4, "the group-barrier form");
    assert!(outside.ops.barriers.iter().filter(|&&m| m & 1 != 0).count() > 1);
    super::PAIRS_IN_WIDEN.set(true);
    let inside = raw(&native);
    assert_eq!(inside.lds_dwords, 1 + 16, "the paired form");
    assert_eq!(inside.ops.barriers.iter().filter(|&&m| m & 1 != 0).count(), 1);
}

#[test]
fn off_and_unset_emit_identical_existing_wave64_programs() {
    let _overrides = Overrides::new(None);
    assert!(
        !wave_pairs(),
        "run the default-off regression without VICTORY_WAVE_PAIRS=1"
    );
    for skip in [0xBF88_0000, 0xBF84_0000] {
        let native = program(skip);
        let p = ir::build(&native.code, true, native.vgprs).expect("IR");
        let wide = p
            .blocks
            .iter()
            .enumerate()
            .filter(|(_, b)| matches!(b.exit, ir::Exit::Branch { .. }))
            .map(|(b, _)| b)
            .collect();
        TEST_WAVE_PAIRS.set(None);
        let unset = lowered_parts(&native, &p, &wide, 32).expect("unset").0;
        validate(&unset.dxil);
        TEST_WAVE_PAIRS.set(Some(false));
        let off = lowered_parts(&native, &p, &wide, 32).expect("off").0;
        validate(&off.dxil);
        assert_eq!(unset.dxil, off.dxil);
    }
}

fn full_lds_program() -> NativeProgram {
    let words = [
        0x340C_0082, // v_lshlrev_b32 v6, 2, v0
        0xD834_0000,
        0x0000_0006, // ds_write_b32 v6, v0
        0xD8D8_0000,
        0x0700_0006, // ds_read_b32 v7, v6
        0xD760_0006,
        0x0001_0107, // v_readlane_b32 s6, v7, 0 (forces lane layout)
        0x7E00_0206, // v_mov_b32 v0, s6
        0x38 << 26 | 0x1C << 18,
        0x80 << 24 | 2 << 16,
    ];
    let mut native = native_of(&words, true, 128);
    let StageIo::Cs(cs) = &mut native.io else {
        unreachable!()
    };
    cs.rsrc2 |= 64 << 15;
    native
}

#[test]
fn full_lds_reserves_pair_words_and_clamps_program_accesses() {
    let _overrides = Overrides::new(Some(true));
    let r = raw(&full_lds_program());
    assert_eq!(r.wave_size, Some(32));
    assert_eq!(r.lds_dwords, 8192);
    assert_eq!(
        r.ops
            .umin_bounds
            .iter()
            .filter(|&&b| b == 8192 - 17 - 1)
            .count(),
        2
    );
    assert_eq!(r.ops.barriers.iter().filter(|&&m| m & 1 != 0).count(), 1);
}

#[test]
fn lane_region_lds_meetings_use_pairs_and_title_barriers_still_sync_the_group() {
    let _overrides = Overrides::new(Some(true));
    let words = [
        0x340C_0082, // v6 = thread * 4
        0x7D88_0000, // v_cmp_gt_u32 vcc, s0, v0
        0xBE8C_246A, // save exec
        0xBF88_0002, // skip the write when exec is empty
        0xD834_0000,
        0x0000_0006, // ds_write_b32 v6, v0
        0xBEFE_040C, // restore exec
        0xD8D8_0000,
        0x0700_0006, // ds_read_b32 v7, v6
        0xD760_0006,
        0x0001_0107, // v_readlane_b32 s6, v7, 0
        0x7E00_0206,
        0x38 << 26 | 0x1C << 18,
        0x80 << 24 | 2 << 16,
        0xBF8A_0000, // the title's s_barrier
    ];
    let mut native = native_of(&words, true, 128);
    let StageIo::Cs(cs) = &mut native.io else {
        unreachable!()
    };
    cs.rsrc2 |= 1 << 15;
    let p = ir::build(&native.code, true, native.vgprs).expect("IR");
    // Deliberately leave the lane branch per-lane: meetings must surround its region.
    let (r, _) = lowered_parts(&native, &p, &HashSet::new(), 32).expect("region meetings");
    validate(&r.dxil);
    assert_eq!(r.wave_size, Some(32));
    assert_eq!(r.lds_dwords, 128 + 17);
    assert_eq!(r.ops.barriers.iter().filter(|&&m| m & 1 != 0).count(), 2);
    assert!(
        r.ops.barriers.contains(&(1 | 2 | 8)),
        "the title's UAV/LDS barrier remains"
    );
}

#[test]
fn split_lds_without_cross_lane_instructions_also_uses_pairs() {
    let _overrides = Overrides::new(Some(true));
    let mut native = native_of(
        &[
            0x340C_0082,
            0xD834_0000,
            0x0000_0006,
            0xD8D8_0000,
            0x0700_0006,
            0x38 << 26 | 0x1C << 18,
            0x80 << 24 | 2 << 16 | 7 << 8,
        ],
        true,
        64,
    );
    let StageIo::Cs(cs) = &mut native.io else {
        unreachable!()
    };
    cs.rsrc2 |= 1 << 15;
    let r = raw(&native);
    assert_eq!(r.wave_size, Some(32));
    assert_eq!(r.lds_dwords, 128 + 9);
    assert_eq!(r.ops.barriers.iter().filter(|&&m| m & 1 != 0).count(), 1);
    assert!(r.ops.volatile_loads > 1, "pair meetings poll");
    assert!(r.ops.barriers.contains(&8), "an LDS meeting fences the program's LDS");
}

#[test]
fn absent_upper_half_and_partial_wave_tail_validate() {
    let _overrides = Overrides::new(Some(true));
    for n in [96, 81] {
        let mut native = program(0xBF88_0000);
        threads(&mut native, n);
        let r = raw(&native);
        assert_eq!(r.wave_size, Some(32));
        assert_eq!(r.lds_dwords, 17);
        assert_eq!(r.ops.wave_counts, usize::from(!n.is_multiple_of(32)));
    }
}

#[test]
fn small_groups_keep_the_unpaired_bytes() {
    let _overrides = Overrides::new(Some(false));
    for n in [16, 32] {
        let native = native_of(
            &[
                0xD760_0006,
                0x0001_0100, // v_readlane_b32 s6, v0, 0
                0x7E00_0206, // v_mov_b32 v0, s6
                0x38 << 26 | 0x1C << 18,
                0x80 << 24 | 2 << 16,
            ],
            true,
            n,
        );
        TEST_WAVE_PAIRS.set(Some(false));
        let old = raw(&native);
        TEST_WAVE_PAIRS.set(Some(true));
        let paired = raw(&native);
        assert_eq!(old.dxil, paired.dxil);
    }
}

#[test]
fn widen_accepts_several_console_waves_only_with_pairs() {
    let _overrides = Overrides::new(Some(true));
    let mut native = program(0xBF88_0000);
    threads(&mut native, 128);
    assert!(super::widen_group(&native, 32, wave_pairs()).is_ok());
    TEST_WAVE_PAIRS.set(Some(false));
    assert!(matches!(
        super::widen_group(&native, 32, wave_pairs()),
        Err(ShaderError::Unsupported {
            what: "wave-wide branches in a thread group of several console waves",
            ..
        })
    ));
}

/// VOP2 with a vector src1 and the ISA's encoded src0 (128..192 are inline integers).
fn vop(op: u32, dst: u32, src0: u32, src1: u32) -> u32 {
    op << 25 | dst << 17 | src1 << 9 | src0
}

/// Each console wave writes its OR to dword thread >> 6; inactive waves leave zero.
fn separate_wave_program(n: u32, looping: bool) -> NativeProgram {
    let mut words = vec![
        vop(22, 10, 134, 0),  // v10 = thread >> 6
        vop(26, 10, 130, 10), // byte offset of this wave's result
        0x7E0A_0281,          // v5 = 1
        vop(27, 6, 191, 0),   // v6 = thread & 63
        vop(22, 6, 129, 6),   // v6 >>= 1
        vop(26, 7, 262, 5),   // v7 = 1 << v6
        0x7E16_0280,          // v11 = 0 (iteration)
    ];
    let head = words.len();
    words.extend_from_slice(&[
        0x7D88_0000, // v_cmp_gt_u32 vcc, s0, v0
        0xBE8C_246A, // s_and_saveexec_b64 s[12:13], vcc
        0xBF88_0000, // patched skip over body
    ]);
    let skip = words.len() - 1;
    words.extend_from_slice(&super::wave::WAVE_OR_V7_TO_S7);
    words.push(0x7E12_0207); // v9 = s7
    if looping {
        words.push(vop(29, 9, 267, 9)); // v9 ^= iteration, so the last iteration is checked
    }
    words.extend_from_slice(&[
        0x38 << 26 | 0x1C << 18 | 1 << 12,
        0x80 << 24 | 2 << 16 | 9 << 8 | 10, // buffer_store_dword v9, v10, ... offen
    ]);
    words[skip] |= (words.len() - skip - 1) as u32;
    words.push(0xBEFE_040C); // restore exec
    if looping {
        // Each console wave loops wave_index + 1 times. The two halves share this bound.
        words.extend_from_slice(&[
            vop(37, 11, 129, 11),       // v_add_nc_u32 v11, 1, v11
            vop(22, 6, 134, 0),         // wave index
            vop(37, 6, 129, 6),         // wave index + 1
            0x7D82_0000 | 6 << 9 | 267, // v_cmp_lt_u32 vcc, v11, v6
            0xBE8C_246A,                // s_and_saveexec_b64 s[12:13], vcc
        ]);
        let back = head as i32 - words.len() as i32 - 1;
        words.push(0xBF89_0000 | u32::from(back as i16 as u16)); // s_cbranch_execnz
        words.push(0xBEFE_040C);
    }
    native_of(&words, true, n)
}

fn on_gpu(n: u32, looping: bool) {
    let _overrides = Overrides::new(Some(true));
    let native = separate_wave_program(n, looping);
    let (p, wide) = ir_and_wide(&native);
    let shader: HostShader = lowered(&native, &p, &wide).expect("paired GPU program lowers");
    validate(&shader.dxil);
    let _one = super::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let host = match Host::new(false) {
        Ok(host) => host,
        Err(e) => {
            eprintln!("no SM 6.6 hardware device ({e}); not run");
            return;
        }
    };
    let (root, pso) = host.compute_pipeline(&shader).expect("paired pipeline");
    for below in [0, 1, 40, 64, 100, 128, 200] {
        let mut ud = vec![0u32; shader.user_data_dwords().max(1) as usize];
        for u in &shader.user_data {
            if let (RootType::Constants, 0, 0) = (u.root, u.slot, u.dword) {
                ud[u.index as usize] = below;
            }
        }
        let out = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![(0, Root::Constants(ud))],
                    views: &[View::RawUav(n / 64)],
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .expect("paired dispatch");
        let want: Vec<u32> = (0..n / 64)
            .map(|w| {
                let bits = (w * 64..(w + 1) * 64)
                    .filter(|&t| t < below)
                    .fold(0, |bits, t| bits | 1 << ((t & 63) >> 1));
                if looping && w * 64 < below {
                    bits ^ w
                } else {
                    bits
                }
            })
            .collect();
        assert_eq!(out[0], want, "group={n}, s0={below}, looping={looping}");
    }
}

#[test]
fn gpu_two_console_waves_take_different_paths() {
    on_gpu(128, false);
}

#[test]
fn gpu_four_console_waves_take_different_paths() {
    on_gpu(256, false);
}

#[test]
fn gpu_console_waves_run_different_numbers_of_exchanges() {
    on_gpu(256, true);
}

fn root_constant(shader: &HostShader, value: u32) -> Vec<(u32, Root)> {
    let mut ud = vec![0; shader.user_data_dwords().max(1) as usize];
    for u in &shader.user_data {
        if let (RootType::Constants, 0, 0) = (u.root, u.slot, u.dword) {
            ud[u.index as usize] = value;
        }
    }
    vec![(0, Root::Constants(ud))]
}

#[test]
fn absent_partner_timeout_program_validates() {
    let _overrides = Overrides::new(Some(true));
    let native = separate_wave_program(128, false);
    let ordinary = raw(&native);
    {
        let _absent = AbsentUpper::new();
        let absent = raw(&native);
        assert_ne!(ordinary.dxil, absent.dxil);
        assert_eq!(ordinary.ops.barriers, absent.ops.barriers);
        assert_eq!(ordinary.ops.shared_atomics, absent.ops.shared_atomics);
        assert_eq!(ordinary.ops.volatile_loads, absent.ops.volatile_loads);
    }
    assert_eq!(ordinary.dxil, raw(&native).dxil, "override restored");
}

#[test]
fn gpu_a_pair_whose_partner_never_arrives_finishes() {
    let _overrides = Overrides::new(Some(true));
    let _absent = AbsentUpper::new();
    let native = separate_wave_program(128, false);
    let (p, wide) = ir_and_wide(&native);
    let shader = lowered(&native, &p, &wide).expect("dead pair lowers");
    validate(&shader.dxil);
    let _one = super::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let host = match Host::new(false) {
        Ok(host) => host,
        Err(e) => {
            eprintln!("no SM 6.6 hardware device ({e}); not run");
            return;
        }
    };
    let (root, pso) = host.compute_pipeline(&shader).expect("dead pair pipeline");
    let d = Dispatch {
        roots: root_constant(&shader, 128),
        views: &[View::RawUav(2)],
        samplers: &[],
        groups: [1, 1, 1],
    };
    let start = std::time::Instant::now();
    let result = host.dispatch(&root, &pso, &d);
    let t = start.elapsed();
    eprintln!("dead pair: {:?}", t);
    let out = result.expect("dead pair dispatch must finish without device removal");
    assert!(t < std::time::Duration::from_secs(2), "dead pair: {t:?}");
    for w in 0..2 {
        let lo = (w * 64..w * 64 + 32).fold(0u32, |bits, t| bits | 1 << ((t & 63) >> 1));
        let hi = (w * 64 + 32..w * 64 + 64).fold(0u32, |bits, t| bits | 1 << ((t & 63) >> 1));
        assert!(
            out[0][w] == lo || out[0][w] == hi,
            "wave {w}: {:#010x}",
            out[0][w]
        );
        assert_ne!(
            out[0][w],
            lo | hi,
            "wave {w} must not receive its partner's bits"
        );
    }
}

/// A uniform, positive s0 iteration count; each iteration ORs changing thread
/// values and XORs the result into v9. Groups deliberately overwrite the same
/// four dwords with identical, group-independent console-wave results.
fn pair_exchange_program() -> (NativeProgram, ir::Program, HashSet<usize>) {
    let mut words = vec![
        vop(22, 10, 134, 0),  // v10 = thread >> 6
        vop(26, 10, 130, 10), // byte offset of this console wave
        0x7E0E_0300,          // v_mov_b32 v7, v0
        0x7E12_0280,          // v_mov_b32 v9, 0
        0xBE86_0380,          // s_mov_b32 s6, 0
    ];
    let head = words.len();
    words.extend_from_slice(&super::wave::WAVE_OR_V7_TO_S7);
    words.extend_from_slice(&[
        vop(29, 9, 7, 9),   // v_xor_b32 v9, s7, v9
        vop(37, 7, 129, 7), // v_add_nc_u32 v7, 1, v7
        0x8006_8106,        // s_add_u32 s6, s6, 1 (SOP2 opcode 0)
        0xBF0A_0006,        // s_cmp_lt_u32 s6, s0 (SOPC opcode 0xa)
    ]);
    let back = head as i32 - words.len() as i32 - 1;
    assert_eq!(back, -25);
    words.push(0xBF85_0000 | u32::from(back as i16 as u16)); // s_cbranch_scc1, -25
    words.extend_from_slice(&[
        0x38 << 26 | 0x1C << 18 | 1 << 12,
        0x80 << 24 | 2 << 16 | 9 << 8 | 10, // buffer_store_dword v9, v10, ... offen
    ]);
    let native = native_of(&words, true, 256);
    let (p, wide) = ir_and_wide(&native);
    assert_eq!(p.blocks.len(), 3);
    assert_eq!(
        p.blocks[1]
            .insts
            .iter()
            .map(|i| i.name())
            .collect::<Vec<_>>(),
        [
            "s_or_saveexec_b64",
            "v_cndmask_b32",
            "v_or_b32",
            "v_or_b32",
            "v_or_b32",
            "v_or_b32",
            "v_permlanex16_b32",
            "v_or_b32",
            "v_readlane_b32",
            "v_or_b32",
            "v_readlane_b32",
            "s_mov_b64",
            "v_xor_b32",
            "v_add_nc_u32",
            "s_add_u32",
            "s_cmp_lt_u32",
            "s_cbranch_scc1",
        ],
        "check the entire decoded loop before lowering or running it",
    );
    assert_eq!(
        p.blocks[1].exit,
        ir::Exit::Branch {
            taken: 1,
            not_taken: 2
        }
    );
    assert!(wide.is_empty(), "the scalar loop is already uniform");
    (native, p, wide)
}

fn pair_exchange_expected(n: u32) -> Vec<u32> {
    (0..4)
        .map(|w| {
            (0..n).fold(0, |acc, i| {
                acc ^ (w * 64..(w + 1) * 64).fold(0, |bits, t| bits | (t + i))
            })
        })
        .collect()
}

#[test]
fn pair_exchange_loop_encodings_and_forms_validate() {
    let _overrides = Overrides::new(Some(true));
    let (native, p, wide) = pair_exchange_program();
    for (name, pairs, local) in [
        ("paired", true, false),
        ("old", false, false),
        ("local32", false, true),
    ] {
        TEST_WAVE_PAIRS.set(Some(pairs));
        let lower = || lowered_parts(&native, &p, &wide, 32);
        let result = if local {
            lower::with_local_waves(lower)
        } else {
            lower()
        };
        match result {
            Ok((r, _)) => validate(&r.dxil),
            Err(e) => eprintln!("{name} does not lower: {e}"),
        }
    }
}

#[test]
#[ignore = "GPU benchmark: cargo test -p victory-shader bench_pair_exchange -- --ignored --nocapture"]
fn gpu_bench_pair_exchange_cost() {
    let _overrides = Overrides::new(Some(true));
    let (native, p, wide) = pair_exchange_program();
    let _one = super::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let host = match Host::new(false) {
        Ok(host) => host,
        Err(e) => {
            eprintln!("no SM 6.6 hardware device ({e}); not run");
            return;
        }
    };
    let mut forms = Vec::new();
    for (name, pairs, local) in [
        ("paired", true, false),
        ("old", false, false),
        ("local32", false, true),
    ] {
        TEST_WAVE_PAIRS.set(Some(pairs));
        let lower = || lowered_parts(&native, &p, &wide, 32);
        let r = match if local {
            lower::with_local_waves(lower)
        } else {
            lower()
        } {
            Ok((r, _)) => r,
            Err(e) => {
                eprintln!("{name} does not lower: {e}");
                continue;
            }
        };
        validate(&r.dxil);
        eprintln!(
            "{name} DXIL: barriers={:?}, shared_atomics={}",
            r.ops.barriers, r.ops.shared_atomics
        );
        let lower = || lowered(&native, &p, &wide);
        let shader = if local {
            lower::with_local_waves(lower)
        } else {
            lower()
        }
        .expect("same lowering");
        assert_eq!(r.dxil, shader.dxil);
        let (root, pso) = host.compute_pipeline(&shader).expect("benchmark pipeline");
        for n in [64, 512] {
            let out = host
                .dispatch(
                    &root,
                    &pso,
                    &Dispatch {
                        roots: root_constant(&shader, n),
                        views: &[View::RawUav(4)],
                        samplers: &[],
                        groups: [1, 1, 1],
                    },
                )
                .expect("benchmark correctness dispatch");
            if !local {
                assert_eq!(out[0], pair_exchange_expected(n), "{name}, N={n}");
            }
            eprintln!(
                "{name} N={n} correctness: {:?}{}",
                out[0],
                if local {
                    " (ran; half-wave values unchecked)"
                } else {
                    " (CPU match)"
                }
            );
        }
        forms.push((name, local, shader, root, pso));
    }
    // Start at 1024 groups, then target 18 ms for the slowest form. Give each
    // N its own group count so both loop lengths stay in the same time range;
    // all three forms of a given N use exactly the same workload.
    let mut slowest = 1.0f64;
    for (name, local, shader, root, pso) in &forms {
        let (out, times) = host
            .dispatch_timed(
                root,
                pso,
                &Dispatch {
                    roots: root_constant(shader, 64),
                    views: &[View::RawUav(4)],
                    samplers: &[],
                    groups: [1024, 1, 1],
                },
                1,
            )
            .expect("benchmark calibration");
        if !local {
            assert_eq!(out[0], pair_exchange_expected(64), "{name} calibration");
        }
        eprintln!(
            "{name} calibration: groups=1024 N=64 GPU={:.3} us",
            times[0]
        );
        slowest = slowest.max(times[0]);
    }
    let workloads: Vec<_> = [64, 512].into_iter().map(|n| {
        let count = (1024.0 * 18_000.0 * 64.0 / (slowest * f64::from(n)))
            .clamp(1.0, 262_144.0) as u32;
        // D3D12 limits each group-count dimension to 65535. The native
        // program ignores group IDs, so a 2D dispatch has identical results.
        let groups = if count <= 65535 { [count, 1, 1] } else { [1024, count.div_ceil(1024), 1] };
        let count = groups.iter().product::<u32>();
        let waves = count * 4;
        eprintln!("benchmark N={n}: groups={groups:?} ({count}), threads/group=256, console_waves={waves}, repeats=7");
        (n, groups, waves)
    }).collect();
    eprintln!(
        "one OR: paired has one pair meeting (4 volatile 64-bit loads, 1 volatile 64-bit store, polls only while the partner is not there yet; no fence, no atomic); old has two group barriers; wave-base setup is outside the loop"
    );
    let mut rows = Vec::new();
    for (name, local, shader, root, pso) in &forms {
        for &(n, groups, console_waves) in &workloads {
            let d = Dispatch {
                roots: root_constant(shader, n),
                views: &[View::RawUav(4)],
                samplers: &[],
                groups,
            };
            // A single warmup confirms the scaled workload is comfortably below
            // the shared GPU's dispatch budget before submitting seven repeats.
            let (out, warmup) = host
                .dispatch_timed(root, pso, &d, 1)
                .expect("benchmark warmup");
            if !local {
                assert_eq!(out[0], pair_exchange_expected(n), "{name}, N={n} warmup");
            }
            if warmup[0] > 50_000.0 {
                eprintln!(
                    "{name} N={n}: warmup {:.3} us; skipping repeats to protect the shared GPU",
                    warmup[0]
                );
                continue;
            }
            let (out, mut times) = host
                .dispatch_timed(root, pso, &d, 7)
                .expect("benchmark timed dispatches");
            if !local {
                assert_eq!(out[0], pair_exchange_expected(n), "{name}, N={n} timed");
            }
            assert_eq!(times.len(), 7);
            times.sort_by(f64::total_cmp);
            rows.push((*name, n, console_waves, times[3], times[0]));
        }
    }
    eprintln!("form       N    median_us       min_us    ns/exchange    us/iteration");
    for &(name, n, console_waves, median, min) in &rows {
        if let Some(&(_, _, _, floor, _)) = rows
            .iter()
            .find(|&&(form, count, ..)| form == "local32" && count == n)
        {
            let delta = median - floor;
            eprintln!(
                "{name:<8} {n:>3} {median:>12.3} {min:>12.3} {:>14.3} {:>15.3}",
                delta * 1000.0 / (f64::from(n) * f64::from(console_waves)),
                delta / f64::from(n)
            );
        } else {
            eprintln!("{name:<8} {n:>3} {median:>12.3} {min:>12.3}            n/a             n/a");
        }
    }
}

/// Restores [`lower::TEST_LATCH_REGIONS`] even if an assertion unwinds.
struct Latch(Option<bool>);

impl Latch {
    fn new(on: bool) -> Self {
        Self(lower::TEST_LATCH_REGIONS.replace(Some(on)))
    }
}

impl Drop for Latch {
    fn drop(&mut self) {
        lower::TEST_LATCH_REGIONS.set(self.0);
    }
}

/// One console wave of 64 threads whose lanes leave a loop one by one, with a wave OR in the
/// loop's latch (the block that also decides who stays, as 2cc4c197ee29e291's LDS flag at
/// 0x470): lane `l` runs `(l >> 4) + 1` rounds (the lower host half at most 2, the
/// upper 4), each round ORs `1 << (l >> 1)` over the lanes still in the loop and XORs that
/// into v9; after the loop every lane XORs the wave OR of `thread & 63` (63) into v9, which
/// is stored at dword `thread`.
fn latch_program() -> (NativeProgram, ir::Program, usize) {
    let mut words = vec![
        0x7E0A_0281,         // v5 = 1
        vop(27, 6, 191, 0),  // v6 = thread & 63
        vop(22, 8, 129, 6),  // v8 = v6 >> 1
        vop(26, 7, 264, 5),  // v7 = 1 << v8
        vop(22, 6, 132, 6),  // v6 >>= 4
        vop(37, 6, 129, 6),  // v6 += 1: this lane's rounds
        vop(26, 10, 130, 0), // v10 = thread * 4
        0x7E12_0280,         // v9 = 0
        0x7E16_0280,         // v11 = 0 (round)
        0xBE8E_047E,         // s_mov_b64 s[14:15], exec
    ];
    let head = words.len();
    words.extend_from_slice(&super::wave::WAVE_OR_V7_TO_S7);
    words.extend_from_slice(&[
        vop(29, 9, 7, 9),           // v_xor_b32 v9, s7, v9
        vop(37, 11, 129, 11),       // v_add_nc_u32 v11, 1, v11
        0x7D82_0000 | 6 << 9 | 267, // v_cmp_lt_u32 vcc, v11, v6
        0xBE8C_246A,                // s_and_saveexec_b64 s[12:13], vcc
    ]);
    let back = head as i32 - words.len() as i32 - 1;
    words.push(0xBF89_0000 | u32::from(back as i16 as u16)); // s_cbranch_execnz head
    words.extend_from_slice(&[
        0xBEFE_040E,        // s_mov_b64 exec, s[14:15]
        vop(27, 7, 191, 0), // v7 = thread & 63
    ]);
    // after the loop, every lane: v9 ^= the wave OR of v7 (63)
    words.extend_from_slice(&super::wave::WAVE_OR_V7_TO_S7);
    words.extend_from_slice(&[
        vop(29, 9, 7, 9), // v_xor_b32 v9, s7, v9
        0x38 << 26 | 0x1C << 18 | 1 << 12,
        0x80 << 24 | 2 << 16 | 9 << 8 | 10, // buffer_store_dword v9, v10, ... offen
    ]);
    let native = native_of(&words, true, 64);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("IR");
    // the loop: one block that is its own header and latch, left per lane
    let latch = (0..p.blocks.len())
        .find(|&b| matches!(p.blocks[b].exit, ir::Exit::Branch { taken, not_taken } if taken == b || not_taken == b))
        .expect("a latch that branches back to itself");
    (native, p, latch)
}

fn latch_expected() -> Vec<u32> {
    let rounds = |l: u32| (l >> 4) + 1;
    (0..64)
        .map(|l| {
            (0..rounds(l)).fold(63, |acc, i| {
                acc ^ (0..64)
                    .filter(|&m| rounds(m) > i)
                    .fold(0, |bits, m| bits | 1 << (m >> 1))
            })
        })
        .collect()
}

/// A loop latch left one lane at a time is a block not every lane runs: the lanes that stayed
/// run it again. Taken as an all-lane block, the halves meet there while some lanes of a host
/// wave already stand at the next meeting – paired meetings fall out of step and time out.
#[test]
fn a_latch_left_lane_by_lane_is_in_its_own_region() {
    let _overrides = Overrides::new(Some(true));
    let (native, p, latch) = latch_program();
    let st = crate::structure::structure(&p).expect("structure");
    {
        let _off = Latch::new(false);
        assert_eq!(
            lower::branches_around(&st, &[latch]),
            Some(vec![]),
            "the old rule: an all-lane latch"
        );
        let (r, _) = lowered_parts(&native, &p, &HashSet::new(), 32).expect("the old rule lowers");
        assert!(
            r.ops.volatile_loads > 0,
            "and pairs the halves inside the loop"
        );
    }
    let _on = Latch::new(true);
    assert_eq!(lower::branches_around(&st, &[latch]), Some(vec![latch]));
    lower::take_needs();
    let refused = lowered_parts(&native, &p, &HashSet::new(), 32);
    assert!(
        matches!(&refused, Err(ShaderError::Unsupported { what, .. }) if lower::needs_every_lane(what)),
        "the wave OR in the latch needs every lane: {:?}",
        refused.as_ref().err()
    );
    assert_eq!(lower::take_needs(), vec![latch]);
    let wide = HashSet::from([latch]);
    let shader = lowered(&native, &p, &wide).expect("the latch taken wave-wide lowers");
    validate(&shader.dxil);
}

#[test]
fn gpu_lanes_leaving_a_latch_one_by_one_keep_the_halves_in_step() {
    let _overrides = Overrides::new(Some(true));
    let _on = Latch::new(true);
    let (native, p, latch) = latch_program();
    let shader = lowered(&native, &p, &HashSet::from([latch])).expect("wave-wide latch");
    validate(&shader.dxil);
    let _one = super::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let host = match Host::new(false) {
        Ok(host) => host,
        Err(e) => {
            eprintln!("no SM 6.6 hardware device ({e}); not run");
            return;
        }
    };
    let (root, pso) = host.compute_pipeline(&shader).expect("latch pipeline");
    let d = Dispatch {
        roots: root_constant(&shader, 0),
        views: &[View::RawUav(64)],
        samplers: &[],
        groups: [256, 1, 1],
    };
    let start = std::time::Instant::now();
    let out = host.dispatch(&root, &pso, &d).expect("latch dispatch");
    let t = start.elapsed();
    eprintln!("latch: {t:?}");
    assert_eq!(out[0], latch_expected());
    assert!(
        t < std::time::Duration::from_secs(1),
        "no pair timed out: {t:?}"
    );
}

/// Sets [`super::TEST_PAIRS_DEBUG`] and [`super::TEST_PAIRS_BARRIER`], restored on drop.
struct Switches(Option<bool>, Option<bool>);

impl Switches {
    fn new(debug: Option<bool>, barrier: Option<bool>) -> Self {
        Self(super::TEST_PAIRS_DEBUG.replace(debug), super::TEST_PAIRS_BARRIER.replace(barrier))
    }
}

impl Drop for Switches {
    fn drop(&mut self) {
        super::TEST_PAIRS_DEBUG.set(self.0);
        super::TEST_PAIRS_BARRIER.set(self.1);
    }
}

#[test]
fn debug_counters_only_with_their_switch() {
    let _overrides = Overrides::new(Some(true));
    let native = separate_wave_program(128, true);
    let unset = {
        let _s = Switches::new(None, None);
        raw(&native)
    };
    let off = {
        let _s = Switches::new(Some(false), None);
        raw(&native)
    };
    assert_eq!(unset.dxil, off.dxil, "off emits what the unset switch does");
    assert!(!off.root_uavs.contains(&super::SLOT_PAIR_DEBUG));
    assert_eq!(off.lds_dwords, 1 + 16);
    let _s = Switches::new(Some(true), None);
    let on = raw(&native);
    assert!(on.root_uavs.contains(&super::SLOT_PAIR_DEBUG), "the counters' root view");
    assert_eq!(on.lds_dwords, 1 + 20, "each half's last meeting, two dwords a console wave");
    assert!(on.ops.volatile_stores > off.ops.volatile_stores, "a meeting notes its number");
    assert_eq!(on.ops.barriers, off.ops.barriers, "no meeting more");
    let _absent = AbsentUpper::new();
    raw(&native);
}

#[test]
fn barrier_switch_meets_one_console_wave_groups_with_group_barriers() {
    let _overrides = Overrides::new(Some(true));
    for n in [64, 128] {
        let native = separate_wave_program(n, true);
        let paired = {
            let _s = Switches::new(None, Some(false));
            raw(&native)
        };
        assert!(paired.ops.volatile_loads > 0, "group of {n}: paired meetings poll");
        let _s = Switches::new(None, Some(true));
        let barrier = raw(&native);
        if n == 64 {
            assert_eq!(barrier.ops.volatile_loads, 0, "no pair words to poll");
            assert!(
                barrier.ops.barriers.iter().filter(|&&m| m & 1 != 0).count() > 1,
                "each exchange waits in group barriers"
            );
        } else {
            assert_eq!(barrier.dxil, paired.dxil, "several console waves a group stay paired");
        }
    }
}

/// The debug view: one dword per counter ([`super::PAIR_DEBUG_DWORDS`]), read back.
fn debug_roots(shader: &HostShader, s0: u32) -> Vec<(u32, Root)> {
    assert_eq!(shader.root_uavs, [super::SLOT_PAIR_DEBUG], "the only root view");
    let mut roots = root_constant(shader, s0);
    roots.push((1, Root::UavOut(vec![0; super::PAIR_DEBUG_DWORDS as usize])));
    roots
}

#[test]
fn gpu_debug_counters_count_a_dead_pair() {
    let _overrides = Overrides::new(Some(true));
    let _s = Switches::new(Some(true), None);
    let _absent = AbsentUpper::new();
    let native = separate_wave_program(128, false);
    let (p, wide) = ir_and_wide(&native);
    let shader = lowered(&native, &p, &wide).expect("dead pair lowers");
    validate(&shader.dxil);
    let _one = super::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let host = match Host::new(false) {
        Ok(host) => host,
        Err(e) => {
            eprintln!("no SM 6.6 hardware device ({e}); not run");
            return;
        }
    };
    let (root, pso) = host.compute_pipeline(&shader).expect("dead pair pipeline");
    let d = Dispatch {
        roots: debug_roots(&shader, 128),
        views: &[View::RawUav(2)],
        samplers: &[],
        groups: [1, 1, 1],
    };
    let (out, times) = host.dispatch_timed(&root, &pso, &d, 1).expect("dead pair dispatch");
    eprintln!("dead pair (debug counters): {:.0} us on the GPU", times[0]);
    let c = &out[1];
    eprintln!("counters {c:?}");
    // Each console wave's lower half waits for an upper half that never comes: one timeout per
    // console wave, at its first meeting, with no partner meeting published.
    assert_eq!(c[0], 2, "timeouts");
    assert_eq!(c[3], 1, "the first meeting (+1)");
    assert_eq!(c[4], 0, "the partner never published");
    assert_eq!(c[5], 1, "this half's first meeting");
}

#[test]
fn gpu_debug_counters_stay_zero_when_every_pair_meets() {
    let _overrides = Overrides::new(Some(true));
    let _s = Switches::new(Some(true), None);
    let native = separate_wave_program(256, true);
    let (p, wide) = ir_and_wide(&native);
    let shader = lowered(&native, &p, &wide).expect("paired program lowers");
    validate(&shader.dxil);
    let _one = super::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let host = match Host::new(false) {
        Ok(host) => host,
        Err(e) => {
            eprintln!("no SM 6.6 hardware device ({e}); not run");
            return;
        }
    };
    let (root, pso) = host.compute_pipeline(&shader).expect("paired pipeline");
    for below in [0, 40, 100, 200] {
        let d = Dispatch {
            roots: debug_roots(&shader, below),
            views: &[View::RawUav(4)],
            samplers: &[],
            groups: [64, 1, 1],
        };
        let out = host.dispatch(&root, &pso, &d).expect("paired dispatch");
        let want: Vec<u32> = (0..4u32)
            .map(|w| {
                let bits = (w * 64..(w + 1) * 64)
                    .filter(|&t| t < below)
                    .fold(0, |bits, t| bits | 1 << ((t & 63) >> 1));
                if w * 64 < below { bits ^ w } else { bits }
            })
            .collect();
        assert_eq!(out[0], want, "s0={below}");
        assert_eq!(out[1], vec![0; super::PAIR_DEBUG_DWORDS as usize], "s0={below}: no slow outcome");
    }
}

#[test]
fn gpu_barrier_switch_runs_one_console_wave_groups() {
    let _overrides = Overrides::new(Some(true));
    let _s = Switches::new(None, Some(true));
    let native = separate_wave_program(64, true);
    let (p, wide) = ir_and_wide(&native);
    let shader = lowered(&native, &p, &wide).expect("barrier form lowers");
    validate(&shader.dxil);
    let _one = super::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let host = match Host::new(false) {
        Ok(host) => host,
        Err(e) => {
            eprintln!("no SM 6.6 hardware device ({e}); not run");
            return;
        }
    };
    let (root, pso) = host.compute_pipeline(&shader).expect("barrier pipeline");
    for below in [0, 1, 40, 64] {
        let d = Dispatch {
            roots: root_constant(&shader, below),
            views: &[View::RawUav(1)],
            samplers: &[],
            groups: [16, 1, 1],
        };
        let out = host.dispatch(&root, &pso, &d).expect("barrier dispatch");
        let bits = (0..64u32).filter(|&t| t < below).fold(0, |bits, t| bits | 1 << ((t & 63) >> 1));
        assert_eq!(out[0], vec![bits], "s0={below}");
    }
}

/// One console wave a group (64 threads) whose halves arrive at their meeting at different
/// times: each lane runs a xorshift loop, the lower half once, the upper half `s0` times (a
/// lane branch leaves the loop), then the wave ORs the lanes' values (one meeting) and stores
/// the OR at dword `thread >> 6`.
fn imbalanced_program() -> NativeProgram {
    let mut words = vec![
        vop(22, 10, 134, 0),          // v10 = thread >> 6
        vop(26, 10, 130, 10),         // byte offset of this console wave's result
        vop(27, 1, 160, 0),           // v1 = thread & 32
        0x7D8A_0000 | 1 << 9 | 128,   // v_cmp_ne_u32 vcc, 0, v1
        0x7E10_0200,                  // v_mov_b32 v8, s0
        vop(1, 1, 129, 8),            // v_cndmask_b32 v1, 1, v8, vcc: the lane's trip count
        0x7E04_0280,                  // v_mov_b32 v2, 0 (iteration)
        0x7E06_0300,                  // v_mov_b32 v3, v0
        0xBE94_047E,                  // s_mov_b64 s[20:21], exec
    ];
    let head = words.len();
    for _ in 0..2 {
        words.extend_from_slice(&[
            vop(26, 4, 141, 3), // v4 = v3 << 13
            vop(29, 3, 260, 3), // v3 ^= v4
            vop(22, 4, 145, 3), // v4 = v3 >> 17
            vop(29, 3, 260, 3),
            vop(26, 4, 133, 3), // v4 = v3 << 5
            vop(29, 3, 260, 3),
        ]);
    }
    words.extend_from_slice(&[
        vop(37, 2, 129, 2),         // v_add_nc_u32 v2, 1, v2
        0x7D82_0000 | 1 << 9 | 258, // v_cmp_lt_u32 vcc, v2, v1
        0xBE8C_246A,                // s_and_saveexec_b64 s[12:13], vcc
    ]);
    let back = head as i32 - words.len() as i32 - 1;
    words.push(0xBF89_0000 | u32::from(back as i16 as u16)); // s_cbranch_execnz head
    words.extend_from_slice(&[
        0xBEFE_0414, // s_mov_b64 exec, s[20:21]
        0x7E0E_0303, // v_mov_b32 v7, v3
    ]);
    words.extend_from_slice(&super::wave::WAVE_OR_V7_TO_S7);
    words.extend_from_slice(&[
        0x7E12_0207, // v_mov_b32 v9, s7
        0x38 << 26 | 0x1C << 18 | 1 << 12,
        0x80 << 24 | 2 << 16 | 9 << 8 | 10, // buffer_store_dword v9, v10, ... offen
    ]);
    native_of(&words, true, 64)
}

fn imbalanced_expected(s0: u32) -> u32 {
    (0..64u32).fold(0, |or, t| {
        let mut x = t;
        for _ in 0..if t & 32 != 0 { s0.max(1) } else { 1 } {
            for _ in 0..2 {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
            }
        }
        or | x
    })
}

/// Paired meetings against the group-barrier form (`VICTORY_WAVE_PAIRS_BARRIER`) when one half
/// of every console wave waits for the other: a polling half takes issue slots from the waves
/// still working, a half in a barrier sleeps.
#[test]
#[ignore = "GPU benchmark: cargo test -p victory-shader bench_pair_imbalance -- --ignored --nocapture"]
fn gpu_bench_pair_imbalance_cost() {
    let _overrides = Overrides::new(Some(true));
    let native = imbalanced_program();
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("IR");
    let none = HashSet::new();
    let _one = super::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let host = match Host::new(false) {
        Ok(host) => host,
        Err(e) => {
            eprintln!("no SM 6.6 hardware device ({e}); not run");
            return;
        }
    };
    let groups = 16384u32;
    let mut rows = Vec::new();
    for (name, barrier) in [("paired", false), ("barrier", true)] {
        let _s = Switches::new(None, Some(barrier));
        let (r, _) = lowered_parts(&native, &p, &none, 32).expect("imbalanced program lowers");
        validate(&r.dxil);
        eprintln!(
            "{name}: volatile loads {}, barriers {:?}",
            r.ops.volatile_loads, r.ops.barriers
        );
        let shader = lowered(&native, &p, &none).expect("same lowering");
        let (root, pso) = host.compute_pipeline(&shader).expect("benchmark pipeline");
        for s0 in [1u32, 16, 64, 256] {
            let d = Dispatch {
                roots: root_constant(&shader, s0),
                views: &[View::RawUav(1)],
                samplers: &[],
                groups: [groups, 1, 1],
            };
            let (out, warmup) = host.dispatch_timed(&root, &pso, &d, 1).expect("warmup");
            assert_eq!(out[0], vec![imbalanced_expected(s0)], "{name}, s0={s0}");
            if warmup[0] > 50_000.0 {
                eprintln!("{name} s0={s0}: warmup {:.0} us; no repeats", warmup[0]);
                continue;
            }
            let (out, mut times) = host.dispatch_timed(&root, &pso, &d, 7).expect("timed");
            assert_eq!(out[0], vec![imbalanced_expected(s0)], "{name}, s0={s0} timed");
            times.sort_by(f64::total_cmp);
            rows.push((name, s0, times[3], times[0]));
        }
    }
    eprintln!("form      s0    median_us     min_us   ({groups} groups of 64, upper half loops s0 times, lower once)");
    for (name, s0, median, min) in rows {
        eprintln!("{name:<8} {s0:>4} {median:>12.1} {min:>10.1}");
    }
}
