//! MandyMenu for any VIctory build: put this DLL beside victory.exe as
//! `xinput1_4.dll`. Windows loads it in place of its own (it passes every
//! XInput call on to the system's), and it starts the menu once the game
//! (GTA VI, Xbox Series 1.0.2.1) is running.
//!
//! The menu is the same code as our built-in one (`spawn.rs`, `vipatch.rs`
//! of victory-hle, compiled in here as they are). What the emulator gave it
//! is supplied here instead: its tick (GameInput's reads, hooked, see
//! [`start`]), its box (a window of our own, [`overlay`]) and the focus check.
#![cfg(windows)]

// `spawn.rs` draws through `victory_gpu::panel_menu`; here that is ours.
extern crate self as victory_gpu;

#[allow(dead_code, clippy::all)]
#[path = "../../victory-hle/src/modules/spawn.rs"]
mod spawn;
#[allow(dead_code, clippy::all)]
#[path = "../../victory-hle/src/modules/vipatch.rs"]
mod vipatch;

mod overlay;
mod start;
mod xinput;
#[cfg(test)]
mod tests;

pub use overlay::panel_menu;

/// What the emulator's GameInput module gave `spawn.rs`.
mod gameinput {
    pub(super) fn window_focused() -> bool {
        crate::overlay::focused()
    }
}

/// Starts the menu's thread when the DLL is loaded.
#[unsafe(no_mangle)]
pub extern "system" fn DllMain(_module: *mut std::ffi::c_void, reason: u32, _reserved: *mut std::ffi::c_void) -> i32 {
    const DLL_PROCESS_ATTACH: u32 = 1;
    if reason == DLL_PROCESS_ATTACH {
        start::begin();
    }
    1
}
