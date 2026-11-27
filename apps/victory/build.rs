// The Agility SDK opt-in (`D3D12SDKVersion`, `D3D12SDKPath` in src/main.rs) only works if the
// executable exports them; a Rust binary exports nothing by itself. Without the exports Windows 10
// loads its inbox D3D12 runtime (shader model 6.5, no mesh shaders) and the title crashes at init
// (2026-11-26: every build made without the old RUSTFLAGS link args did).
fn main() {
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bin=victory=/EXPORT:D3D12SDKVersion,DATA");
        println!("cargo:rustc-link-arg-bin=victory=/EXPORT:D3D12SDKPath,DATA");
    }
    println!("cargo:rerun-if-changed=build.rs");
}
