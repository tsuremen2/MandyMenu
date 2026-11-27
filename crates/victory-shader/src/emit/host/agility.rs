//! The Agility SDK opt-in for this crate's test binary.
//!
//! Windows 10's inbox D3D12 runtime reports shader model 6.5 at most, so
//! every test that asks [`super::Host::new`] for an SM 6.6 device skipped
//! (or, where it needs one, failed) on a card that runs SM 6.6 fine under
//! the `victory` executable. That executable opts into the Agility SDK
//! (`apps/victory/src/main.rs`: `D3D12SDKVersion`, `D3D12SDKPath`); the test
//! binary now makes the same two exports, and [`deploy`] puts the runtime in
//! `D3D12\` beside it before the first D3D12 call.
//!
//! Where the runtime comes from, in order: `VICTORY_AGILITY_DIR` (a folder
//! holding `D3D12Core.dll`), then a `D3D12` folder beside a built `victory`
//! (`<target>/{release,release-lto,debug}/D3D12`), then `tools/d3d12` in a
//! folder above this crate. Without one the inbox runtime stays, and the
//! tests skip as before.

use std::path::{Path, PathBuf};
use std::sync::Once;

/// A pointer to a static C string, for the `D3D12SDKPath` export.
#[repr(transparent)]
pub struct SdkPath(*const u8);
// SAFETY: it points at a static, immutable C string.
unsafe impl Sync for SdkPath {}

/// The Agility SDK version the runtime in `D3D12\` must be (1.620, as for
/// the executable).
#[used]
#[unsafe(no_mangle)]
#[allow(non_upper_case_globals)]
pub static D3D12SDKVersion: u32 = 620;

#[used]
#[unsafe(no_mangle)]
#[allow(non_upper_case_globals)]
pub static D3D12SDKPath: SdkPath = SdkPath(c".\\D3D12\\".as_ptr().cast());

// MSVC's link.exe exports no statics of a program by itself (lld-link does),
// and build-script link arguments do not reach a library's unit-test binary:
// the linker directive section names the exports from the object itself.
#[cfg(target_env = "msvc")]
#[used]
#[unsafe(link_section = ".drectve")]
static EXPORTS: [u8; 56] = *b" /EXPORT:D3D12SDKVersion,DATA /EXPORT:D3D12SDKPath,DATA ";

const FILES: [&str; 3] = [
    "D3D12Core.dll",
    "d3d12SDKLayers.dll",
    "D3D12StateObjectCompiler.dll",
];

fn source() -> Option<PathBuf> {
    let has_core = |d: &Path| d.join("D3D12Core.dll").is_file();
    if let Some(dir) = std::env::var_os("VICTORY_AGILITY_DIR") {
        return Some(PathBuf::from(dir)).filter(|d| has_core(d));
    }
    let exe = std::env::current_exe().ok()?;
    // <target>/<profile>/deps/<test>.exe
    let target = exe.parent()?.parent()?.parent()?;
    let built = ["release", "release-lto", "debug"]
        .iter()
        .map(|p| target.join(p).join("D3D12"));
    let tools = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .map(|a| a.join("tools").join("d3d12"));
    built.chain(tools).find(|d| has_core(d))
}

/// Copies the runtime beside the test binary once, before any D3D12 call.
/// Tests run in parallel: each file is copied under a unique name and then
/// renamed into place, so no test sees a half-written DLL.
///
/// Only with `VICTORY_GPU_TESTS=1`: the card is shared with game runs, and a
/// test with a bad binding once hung it (TDR). Without it the built-in runtime
/// answers (SM 6.5 on Windows 10) and the hardware tests skip, as before.
pub fn deploy() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if std::env::var_os("VICTORY_GPU_TESTS").is_none_or(|v| v != "1") {
            return;
        }
        let Some(dir) = std::env::current_exe()
            .ok()
            .and_then(|e| Some(e.parent()?.join("D3D12")))
        else {
            return;
        };
        if dir.join("D3D12Core.dll").is_file() {
            return;
        }
        let Some(from) = source() else {
            return;
        };
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        for name in FILES {
            let src = from.join(name);
            if !src.is_file() {
                continue;
            }
            let part = dir.join(format!("{name}.{}.part", std::process::id()));
            if std::fs::copy(&src, &part).is_ok() && std::fs::rename(&part, dir.join(name)).is_err() {
                let _ = std::fs::remove_file(&part);
            }
        }
    });
}
