//! Threads of a relabelled compute program each get their own id however
//! the host GPU puts a group's threads into waves.
//!
//! A translated compute program that reads other lanes relabels each
//! thread so that its host lane is its console lane (`Lower::thread_id`).
//! For 2-D and 3-D groups the relabelling takes its runs of ids from a
//! group-shared ticket (`Lower::console_flat`): an RTX 5070 Ti puts 16 by 2
//! tiles of such groups into one wave, where rounding the wave's first flat
//! id gave two waves one base.
//!
//! Ported from marvisak/victory PR #2126 (0xkn0wh3r3), GPL-3.0-or-later;
//! the PR's `dxc.exe` wave-layout probe is not taken. Runs on the hardware
//! device only (skipped without one).

use super::host::{Dispatch, Host, Root, View};
use super::HostShader;
use crate::native::{
    ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
};

/// A console wave32 program that reads lanes (`v_mbcnt`, so it is
/// relabelled) and stores 1 at its thread's flat id, `y * x_size + x`, in a
/// group of `[x, y, 1]`: every slot of the group must hold 1, where ids
/// repeated by the relabelling leave some at 0.
fn marks_its_thread(shape: [u32; 2]) -> HostShader {
    let [x, y] = shape;
    assert!(x <= 64, "an inline multiplier");
    let mbcnt = [0xD765_0005_u32, 0x0001_00C1]; // v_mbcnt_lo_u32_b32 v5, -1, 0
    let code: Vec<u32> = vec![
        0xBE84_0300, // s_mov_b32 s4, s0
        0xBE85_0380, // s_mov_b32 s5, 0
        0xF408_0A02,
        0xFA00_0000, // s_load_dwordx4 s[40:43], s[4:5], 0x0
        mbcnt[0],
        mbcnt[1],
        0x0B << 25 | 3 << 17 | 1 << 9 | (128 + x), // v_mul_u32_u24 v3, x, v1
        0x4A06_0700,                               // v_add_nc_u32 v3, v0, v3
        0x3408_0682,                               // v_lshlrev_b32 v4, 2, v3
        0x7E0C_0281,                               // v_mov_b32 v6, 1
        0xBF8C_C07F,                               // s_waitcnt lgkmcnt(0)
        0xE070_1000,
        0x800A_0604, // buffer_store_dword v6, v4, s[40:43], 0 offen
        0xBF81_0000, // s_endpgm
    ];
    let native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 8,
        layout: vec![RootParam {
            root: RootType::Table,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data: 0,
            slot: 0,
        }],
        used: vec![UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 4,
            user_data: 0,
            slot: 0,
        }],
        // One user SGPR; thread ids x and y.
        io: StageIo::Cs(ComputeIo {
            rsrc2: 1 << 1 | 1 << 11,
            threads: [x, y, 1],
        }),
        code: code.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    // (ours: the permlane tests' lowering at a 32-lane host wave, DXIL validated)
    super::permlane_tests::lowered(&native, 32).expect("lower")
}

/// Every thread of a relabelled program gets its own id, in group shapes
/// whose host waves are aligned runs and in shapes whose waves are not
/// (16 by 2 tiles and uneven splits on an RTX 5070 Ti).
#[test]
fn relabelled_threads_each_get_their_own_id() {
    let _one = super::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Ok(host) = Host::new(false) else {
        eprintln!("no SM 6.6 hardware device; skipped");
        return;
    };
    let mut wrong = Vec::new();
    for shape in [
        [64, 1],
        [8, 8],
        [16, 16],
        [32, 2],
        [32, 8],
        [64, 4],
        [24, 8],
        [12, 12],
        [10, 10],
    ] {
        let cs = marks_its_thread(shape);
        let (root, pso) = host
            .compute_pipeline(&cs)
            .unwrap_or_else(|e| panic!("{shape:?}: {e}"));
        let n = shape[0] * shape[1];
        let ud = vec![0u32; cs.user_data_dwords().max(1) as usize];
        let out = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![(0, Root::Constants(ud))],
                    views: &[View::RawUav(n)],
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .unwrap_or_else(|e| panic!("{shape:?}: {e}"));
        let marked = out[0].iter().filter(|&&v| v == 1).count();
        eprintln!("{shape:?}: {marked} of {n} ids marked");
        if marked != n as usize {
            wrong.push(format!("{shape:?}: {marked} of {n}"));
        }
    }
    assert!(wrong.is_empty(), "ids repeated: {wrong:?}");
}

/// (ours) Without a device: the relabelled programs of every shape lower
/// and pass the DXIL validator, the 2-D ones with their ticket (a
/// group-shared word, a barrier and an atomic add), the 1-D one without.
#[test]
fn relabelled_programs_validate_with_and_without_the_ticket() {
    let one_d = marks_its_thread([64, 1]).dxil.len();
    for shape in [[8, 8], [32, 2], [24, 8], [10, 10]] {
        let cs = marks_its_thread(shape);
        // The ticket's code makes the 2-D form longer than the 1-D one.
        assert!(cs.dxil.len() > one_d, "{shape:?}: {} <= {one_d} bytes", cs.dxil.len());
    }
}
