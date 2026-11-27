//! CPU regressions for the exact cool_fox translation fixes; no GPU dispatch.

use super::{HostShader, lower, wave64_tests::native_of};
use crate::{ShaderError, ir, resource, structure};
use crate::ir::Reg;

struct HostWave(Option<u32>);
impl HostWave {
    fn new(width: u32) -> Self {
        Self(lower::TEST_HOST_WAVE.replace(Some(width)))
    }
}
impl Drop for HostWave {
    fn drop(&mut self) {
        lower::TEST_HOST_WAVE.set(self.0);
    }
}

#[test]
fn mask_scc_read_by_scalar_or_vector_alu_is_data() {
    let native = native_of(&[
        0x7D84_0080, // v_cmp_eq_u32 vcc, 0, v0
        0x8792_7E6A, // s_and_b64 s[18:19], vcc, exec
        0x8506_8081, // s_cselect_b32 s6, 1, 0
    ], true, 64);
    let p = ir::build(&native.code, true, 32).unwrap();
    let st = structure::structure(&p).unwrap();
    let select = p.blocks[0].insts.iter().find(|i| i.name() == "s_cselect_b32").unwrap();
    assert!(st.scc_some.contains_key(&select.read(Reg::Scc).unwrap()));
    assert!(lower::reads_mask_as_data(&st, select));
    // The classifier handles implicit SCC reads regardless of the ALU family.
    let mut vector = select.clone();
    vector.fields = p.blocks[0].insts.iter().find(|i| i.name().starts_with("v_cmp")).unwrap().fields.clone();
    assert!(lower::reads_mask_as_data(&st, &vector));
    let mut plain = st.clone();
    plain.scc_some.clear();
    assert!(!lower::reads_mask_as_data(&plain, select));
    assert!(!lower::reads_mask_as_data(&plain, &vector));
}

#[test]
fn restored_scalar_lanes_lower_even_with_unknown_other_lanes() {
    for source in [0u32, 128 + 7] { // root constant s0, or inline 7
        let native = native_of(&[
            0x7E0E_030F, // v7 = unknown v15 (other lanes are reduction scratch)
            0xD761_0007, 0x0001_0600 | source, // v_writelane v7, source, 3
            0xD761_0007, 0x0001_0889, // another lane holds 9
            0xD760_0006, 0x0001_0707, // v_readlane s6, v7, 3
            0x7E04_0206, // v2 = s6
            0xE070_0000, 0x8002_0200, // store v2 through s[8:11]
        ], true, 64);
        let p = ir::build(&native.code, true, 16).unwrap();
        let st = structure::structure(&p).unwrap();
        let mut res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let (site, read) = p.blocks.iter().enumerate().flat_map(|(b, block)| {
            block.insts.iter().enumerate().map(move |(i, inst)| ((b, i), inst))
        }).find(|(_, i)| i.name() == "v_readlane_b32").unwrap();
        let expected = if source == 0 {
            let save = p.blocks[0].insts.iter().find(|i| i.name() == "v_writelane_b32").unwrap();
            resource::Moved::Value(save.read(Reg::S(0)).unwrap())
        } else {
            resource::Moved::Const(7)
        };
        assert_eq!(res.restored_lanes.get(&site), Some(&expected));
        assert!(read.write(Reg::S(6)).is_some());
        let io = crate::io::raise(&p, &native).unwrap();
        let _host = HostWave::new(32);
        let run = |res: &resource::Resources| lower::lower(&lower::Parts {
            native: &native, p: &p, st: &st, io: &io, res,
            inputs: vec![], outputs: vec![], prims: vec![], mesh_stride: 0,
        });
        let restored = run(&res).expect("the overwritten lane is a scalar");
        res.restored_lanes.clear();
        let exchanged = run(&res).expect("ordinary lane exchange");
        assert!(restored.ops.barriers.len() < exchanged.ops.barriers.len(),
            "the scalar restore avoids the lane exchange: {:?} vs {:?}", restored.ops, exchanged.ops);
    }
}

#[test]
fn lane_restore_proof_stops_at_blocks_overwrites_and_modifiers() {
    let cases: &[(&[u32], bool, bool)] = &[
        (&[0xD761_0007, 0x0001_0600, 0xBF82_0000, 0xD760_0006, 0x0001_0707], true, false),
        (&[0xD761_0007, 0x0001_0600, 0x7E0E_0280, 0xD760_0006, 0x0001_0707], true, false),
        (&[0xD761_0107, 0x0001_0600, 0xD760_0006, 0x0001_0707], true, false),
        (&[0xD761_0007, 0x0001_0600, 0xD760_0106, 0x0001_0707], true, false),
        (&[0xD761_0007, 0x0001_5000, 0xD760_0006, 0x0001_5107], false, false),
        (&[0xD761_0007, 0x0001_5000, 0xD760_0006, 0x0001_5107], true, true),
    ];
    for &(words, wave64, found) in cases {
        let body = [words, &[0x7E04_0307][..]].concat(); // ordinary use of v7 prevents IR unspill
        let native = native_of(&body, wave64, if wave64 { 64 } else { 32 });
        let p = ir::build(&native.code, wave64, 16).unwrap();
        let st = structure::structure(&p).unwrap();
        let res = resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        assert_eq!(!res.restored_lanes.is_empty(), found, "{words:x?}, wave64={wave64}");
    }
}

fn empty_shader() -> HostShader {
    HostShader {
        stage: crate::native::HwStage::Cs, dxil: vec![], user_data: vec![],
        samplers: vec![], static_samplers: vec![], root_cbvs: vec![],
        root_srvs: vec![], root_uavs: vec![], root_indexed_views: vec![], half_views: vec![],
    }
}

#[test]
fn unsupported_wave64_keeps_the_pairs_probe_and_retry_clears_it() {
    let _host = HostWave::new(32);
    let result = super::without_pairs(|| super::supported((empty_shader(), Some(64))));
    assert!(matches!(result, Err(ShaderError::Unsupported { what: "no wave32 lowering for this wave64 program", .. })));
    assert!(super::left_wave64(), "shader_cache must retry with pairs");
    assert!(super::supported((empty_shader(), Some(32))).is_ok());
    assert!(!super::left_wave64(), "a successful threaded lowering clears the probe");
    let _wide = HostWave::new(64);
    assert!(super::supported((empty_shader(), Some(64))).is_ok());
    assert!(super::left_wave64());
    assert!(super::supported((empty_shader(), None)).is_ok());
    assert!(!super::left_wave64());
}
