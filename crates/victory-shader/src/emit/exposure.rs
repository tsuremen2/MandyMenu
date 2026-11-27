//! Instant eye adaptation (`VICTORY_EXPOSURE_SNAP`).
//!
//! Ported from next c61e46bc (hyperion, branch `swarm-haze`): the snap part
//! only. Next's `VICTORY_EXPOSURE_STUB` stand-in (and its `force` mode)
//! sits on a stand-in framework this base does not have, so it is not here.
//!
//! The title's exposure-adaptation pixel program (`00fae01469d3945d`)
//! writes one 1x1 target. It computes target EV from measured average luminance
//! and moves the previous EV toward it by `dt * clamp(abs(target - previous) * rate,
//! min_speed, max_speed)`. It takes the target directly when the step is
//! below a threshold or the EVs are equal. The constant buffer supplies dt
//! and the speeds. The step is sized for 30-60 fps frames (dt is most
//! likely clamped on the CPU side; not checked), so at 0.4-2 fps a large
//! change of exposure (a camera cut, a cutscene's start) takes 20-40 frames,
//! 15-30 seconds of white or hazy output. Bench shots were uniform white at
//! 25 seconds after a cut; a cutscene start was white at 3-13 seconds, hazy
//! at 18, and right at 25.
//!
//! `VICTORY_EXPOSURE_SNAP` changes the branch at byte 0x254 of
//! `NativeProgram::code` from `s_cbranch_vccnz` to `s_branch`, keeping its
//! +12-dword target at 0x288. It always takes the current measurement's target,
//! matching the title's reset pixel program (`42ac930cbc57650f`). This avoids
//! frame-count lag at low frame rates, but gives up gradual adaptation.

use super::HostShader;
use crate::ShaderError;

/// One instruction word of a program's native code to replace: `put` in
/// place of `expect` at byte `offset` of `NativeProgram::code`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodePatch {
    pub offset: usize,
    pub expect: u32,
    pub put: u32,
}

/// The containers `VICTORY_EXPOSURE_SNAP` patches by default (the title's eye adaptation).
pub const SNAP_HASHES: &[&str] = &["00fae01469d3945d"];

/// `s_cbranch_vccnz` to the adaptation's "take the target" path made an `s_branch` to the same place.
pub const SNAP_PATCH: CodePatch = CodePatch {
    offset: 0x254,
    expect: 0xBF87_000C,
    put: 0xBF82_000C,
};

/// Applies `patch` to `code`: an error (nothing changed) when the offset is out of range or not
/// 4-byte aligned, or when the word there is neither `expect` nor already `put`.
pub fn patch_code(code: &mut [u8], patch: &CodePatch) -> Result<(), ShaderError> {
    let error = |what| ShaderError::Unsupported {
        offset: patch.offset,
        what,
    };
    if !patch.offset.is_multiple_of(4) {
        return Err(error("a patch at an unaligned offset"));
    }
    let word = patch
        .offset
        .checked_add(4)
        .and_then(|end| code.get_mut(patch.offset..end))
        .ok_or_else(|| error("a patch past the end of the program"))?;
    if word == patch.put.to_le_bytes() {
        return Ok(());
    }
    if word != patch.expect.to_le_bytes() {
        return Err(error("a patch where the program holds another instruction"));
    }
    word.copy_from_slice(&patch.put.to_le_bytes());
    Ok(())
}

/// The program of `container` with [`SNAP_PATCH`] applied, translated.
pub fn snap(container: &[u8]) -> Result<HostShader, ShaderError> {
    super::translate_changed(container, |code| patch_code(code, &SNAP_PATCH))
}

#[cfg(test)]
mod tests {
    use super::{CodePatch, SNAP_PATCH, patch_code, snap};

    const S_ENDPGM: u32 = 0xBF81_0000;

    #[test]
    fn patch_replaces_only_the_expected_word_and_is_idempotent() {
        let mut bytes = vec![0; SNAP_PATCH.offset + 8];
        bytes[SNAP_PATCH.offset..SNAP_PATCH.offset + 4]
            .copy_from_slice(&SNAP_PATCH.expect.to_le_bytes());
        let mut expected = bytes.clone();
        expected[SNAP_PATCH.offset..SNAP_PATCH.offset + 4]
            .copy_from_slice(&SNAP_PATCH.put.to_le_bytes());
        patch_code(&mut bytes, &SNAP_PATCH).unwrap();
        assert_eq!(bytes, expected);
        patch_code(&mut bytes, &SNAP_PATCH).unwrap();
        assert_eq!(bytes, expected);
    }

    #[test]
    fn rejected_patches_leave_every_byte_unchanged() {
        let bytes: Vec<u8> = [S_ENDPGM, SNAP_PATCH.expect]
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect();
        for (offset, len, what) in [
            (0, 8, "a patch where the program holds another instruction"),
            (4, 7, "a patch past the end of the program"),
            (8, 8, "a patch past the end of the program"),
            (usize::MAX - 3, 8, "a patch past the end of the program"),
            (1, 8, "a patch at an unaligned offset"),
        ] {
            let patch = CodePatch {
                offset,
                ..SNAP_PATCH
            };
            let mut changed = bytes[..len].to_vec();
            let error = patch_code(&mut changed, &patch).unwrap_err();
            assert!(matches!(
                error,
                crate::ShaderError::Unsupported { offset: at, what: why }
                    if at == offset && why == what
            ));
            assert_eq!(changed, bytes[..len]);
        }
    }

    #[test]
    fn snap_patch_changes_the_branch_condition_but_keeps_its_target() {
        let decode = |word: u32| {
            let mut words = vec![word, S_ENDPGM];
            // The decoder follows branches, so the +12 target must also hold an end.
            words.resize((word & 0xFFFF) as usize + 2, S_ENDPGM);
            let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            crate::gfx10::decode(&bytes).unwrap()
        };
        let before = decode(SNAP_PATCH.expect);
        let after = decode(SNAP_PATCH.put);
        assert_eq!(before[0].name(), Some("s_cbranch_vccnz"));
        assert_eq!(after[0].name(), Some("s_branch"));
        assert_eq!(before[0].words[0] & 0xFFFF, after[0].words[0] & 0xFFFF);
    }

    #[test]
    fn snap_translates_a_local_container_with_different_dxil() {
        let Some(path) = std::env::var_os("VICTORY_TEST_SNAP_CONTAINER") else {
            return;
        };
        let bytes = std::fs::read(path).expect("read VICTORY_TEST_SNAP_CONTAINER");
        let snapped = snap(&bytes).expect("translate the snapped exposure program");
        let original =
            super::super::translate(&bytes).expect("translate the original exposure program");
        assert_ne!(snapped.dxil, original.dxil);
        eprintln!(
            "VICTORY_TEST_SNAP_CONTAINER: original and snapped programs translate; DXIL differs"
        );
    }
}
