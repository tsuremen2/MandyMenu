// The system xinput1_4.dll's ordinal-only exports, so that this DLL can stand
// in for it beside victory.exe (src/xinput.rs forwards every one).
fn main() {
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        for ordinal in [100, 101, 102, 103, 104, 108] {
            println!("cargo:rustc-cdylib-link-arg=/EXPORT:XInputOrdinal{ordinal}=mandymenu_xinput_{ordinal},@{ordinal},NONAME");
        }
    }
    println!("cargo:rerun-if-changed=build.rs");
}
