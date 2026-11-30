//! Getting the menu going inside someone's VIctory build: find the game's
//! image in the process, then make the game's input reads come through the
//! menu's tick first, the way our own build calls it (from GameInput's
//! `GetCurrentReading`, on whichever game thread reads input).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualProtect, VirtualQuery};
use windows_sys::Win32::UI::Shell::SHGetFolderPathW;

/// The game image's checks, as `spawn.rs` makes them: its cheat table and two
/// of the function pointers in it.
const CHEAT_TABLE: usize = 0x63B_6D10;
const CHEAT_8: usize = 0x301_3300;
const CHEAT_15: usize = 0x301_3470;
/// GameInput's import slot in this build (only to say so in the log).
const GAMEINPUT_SLOT: usize = 0x679_3F10;
/// `IGameInput::GetCurrentReading`'s place in the interface.
const CURRENT_READING: usize = 4;

static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static STARTED: AtomicBool = AtomicBool::new(false);

/// Called once, from `DllMain`: the rest runs on a thread of its own.
pub fn begin() {
    if STARTED.swap(true, Ordering::Relaxed) {
        return;
    }
    std::thread::Builder::new()
        .name("mandymenu".into())
        .spawn(|| {
            if let Err(why) = std::panic::catch_unwind(run) {
                tracing::error!(?why, "mandymenu: stopped");
            }
        })
        .ok();
}

/// The menu's data folder, made if missing: `VICTORY_SPAWN_DATA` when set,
/// else `Documents\MandyMenu`.
fn data_folder() -> Option<std::path::PathBuf> {
    if let Some(set) = std::env::var_os("VICTORY_SPAWN_DATA").filter(|v| !v.is_empty()) {
        let folder = std::path::PathBuf::from(set);
        std::fs::create_dir_all(&folder).ok()?;
        return Some(folder);
    }
    let mut path = [0u16; 260];
    // SAFETY: CSIDL_PERSONAL (5) into a MAX_PATH buffer.
    let hr = unsafe { SHGetFolderPathW(std::ptr::null_mut(), 5, std::ptr::null_mut(), 0, path.as_mut_ptr()) };
    if hr < 0 {
        return None;
    }
    let n = path.iter().position(|&c| c == 0).unwrap_or(0);
    let folder = std::path::PathBuf::from(String::from_utf16_lossy(&path[..n])).join("MandyMenu");
    std::fs::create_dir_all(&folder).ok()?;
    Some(folder)
}

/// A log of what the menu does, `mandymenu.log` in the data folder.
fn log_to(folder: &std::path::Path) {
    if let Ok(file) = std::fs::File::create(folder.join("mandymenu.log")) {
        let _ = tracing_subscriber::fmt()
            .with_writer(std::sync::Mutex::new(file))
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .try_init();
    }
}

fn run() {
    let folder = data_folder();
    if let Some(folder) = &folder {
        log_to(folder);
    }
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "mandymenu: loaded");
    if std::env::var_os("VICTORY_SPAWN").is_some_and(|v| v == "0") {
        tracing::info!("mandymenu: VICTORY_SPAWN=0, staying off");
        return;
    }
    // SAFETY: the process's own main image.
    if unsafe { built_in() } {
        tracing::info!("mandymenu: this VIctory build has MandyMenu built in (start it with VICTORY_SPAWN=1); staying off");
        return;
    }
    // The menu's own switches (spawn.rs reads them).
    // SAFETY: before the menu's first tick, which is the first to read them;
    // no other code in the process reads these names.
    unsafe {
        std::env::set_var("VICTORY_SPAWN", "1");
        if let Some(folder) = &folder
            && std::env::var_os("VICTORY_SPAWN_DATA").is_none()
        {
            std::env::set_var("VICTORY_SPAWN_DATA", folder);
        }
    }
    crate::overlay::start();
    let mut said = false;
    loop {
        // SAFETY: plain queries and reads of committed, readable memory.
        match unsafe { find_title() } {
            Some(base) => {
                tracing::info!(base = format_args!("{base:#x}"), "mandymenu: found the game");
                // SAFETY: the checked game image.
                if unsafe { hook_input(base) } {
                    tracing::info!("mandymenu: on (F5 opens the menu)");
                    return;
                }
            }
            None if !said => {
                said = true;
                tracing::info!("mandymenu: waiting for the game (GTA VI, Xbox Series 1.0.2.1)");
            }
            None => {}
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Whether victory.exe is a build with MandyMenu inside (ours): then that one
/// is used, never both.
unsafe fn built_in() -> bool {
    const MARK: &[u8] = b"spawn: MandyMenu on (F5";
    unsafe {
        let base = GetModuleHandleW(std::ptr::null()) as usize;
        if base == 0 {
            return false;
        }
        let pe = base + *((base + 0x3C) as *const u32) as usize;
        let sections = *((pe + 6) as *const u16) as usize;
        let first = pe + 0x18 + *((pe + 0x14) as *const u16) as usize;
        for i in 0..sections {
            let header = first + i * 40;
            let size = *((header + 8) as *const u32) as usize;
            let at = *((header + 12) as *const u32) as usize;
            let flags = *((header + 36) as *const u32);
            if flags & 0x4000_0000 == 0 || size == 0 {
                continue;
            }
            let bytes = std::slice::from_raw_parts((base + at) as *const u8, size);
            if bytes.windows(MARK.len()).any(|w| w == MARK) {
                return true;
            }
        }
        false
    }
}

fn readable(protect: u32) -> bool {
    protect & 0x100 == 0 && protect & (0x02 | 0x04 | 0x08 | 0x20 | 0x40 | 0x80) != 0
}

/// The committed, readable region `at` is in, if it is.
unsafe fn region(at: usize) -> Option<MEMORY_BASIC_INFORMATION> {
    unsafe {
        let mut info: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
        let n = VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>());
        (n != 0 && info.State == MEM_COMMIT && readable(info.Protect)).then_some(info)
    }
}

/// Is `base` the game image: its headers, then the cheat table's pointers?
unsafe fn is_title(base: usize) -> bool {
    unsafe {
        if *(base as *const u16) != 0x5A4D {
            return false;
        }
        let lfanew = *((base + 0x3C) as *const u32) as usize;
        if !(0x40..0x1000).contains(&lfanew) || *((base + lfanew) as *const u32) != 0x4550 {
            return false;
        }
        let size = *((base + lfanew + 0x50) as *const u32) as usize;
        if size < CHEAT_TABLE + 16 * 8 {
            return false;
        }
        let table = base + CHEAT_TABLE;
        let Some(info) = region(table) else { return false };
        if info.BaseAddress as usize + info.RegionSize < table + 16 * 8 {
            return false;
        }
        let table = table as *const usize;
        *table.add(8) == base + CHEAT_8 && *table.add(15) == base + CHEAT_15
    }
}

/// The game's image in this process, by walking its memory.
unsafe fn find_title() -> Option<usize> {
    unsafe {
        let mut at = 0x1_0000usize;
        while at < 0x7FFF_FFFF_0000 {
            let mut info: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            if VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) == 0 {
                break;
            }
            let base = info.BaseAddress as usize;
            if info.State == MEM_COMMIT
                && base == info.AllocationBase as usize
                && readable(info.Protect)
                && info.RegionSize >= 0x1000
                && is_title(base)
            {
                return Some(base);
            }
            at = base + info.RegionSize.max(0x1000);
        }
        None
    }
}

/// GameInput's import slot in the game, once the emulator has filled it.
unsafe fn gameinput_slot(base: usize) -> Option<usize> {
    unsafe {
        let pe = base + *((base + 0x3C) as *const u32) as usize;
        let size = *((pe + 0x50) as *const u32) as usize;
        let imports = *((pe + 0x18 + 0x78) as *const u32) as usize;
        if imports == 0 {
            return None;
        }
        let mut d = base + imports;
        while *((d + 12) as *const u32) != 0 {
            let name = std::ffi::CStr::from_ptr((base + *((d + 12) as *const u32) as usize) as *const i8);
            if name.to_bytes().to_ascii_lowercase().starts_with(b"gameinput") {
                let slot = base + *((d + 16) as *const u32) as usize;
                let bound = *(slot as *const usize);
                if slot - base != GAMEINPUT_SLOT {
                    tracing::info!(slot = format_args!("{:#x}", slot - base), "mandymenu: GameInput's import is not where this build has it");
                }
                // Filled: a function outside the image (unfilled, it names the import).
                return (bound != 0 && bound >> 63 == 0 && !(base..base + size).contains(&bound)).then_some(bound);
            }
            d += 20;
        }
        None
    }
}

/// Makes GameInput's `GetCurrentReading` call the menu's tick first.
unsafe fn hook_input(base: usize) -> bool {
    unsafe {
        let Some(create) = gameinput_slot(base) else { return false };
        let mut object = 0usize;
        let hr = std::mem::transmute::<usize, unsafe extern "system" fn(*mut usize) -> i32>(create)(&mut object);
        if hr < 0 || object == 0 {
            tracing::warn!(hr, "mandymenu: GameInputCreate failed");
            return false;
        }
        let vtable = *(object as *const usize);
        let slot = (vtable + 8 * CURRENT_READING) as *mut usize;
        if *slot == current_reading as *const () as usize {
            return true;
        }
        let mut old = 0u32;
        if VirtualProtect(slot.cast(), 8, 0x04, &mut old) == 0 {
            tracing::warn!("mandymenu: GameInput's table could not be written");
            return false;
        }
        ORIGINAL.store(*slot, Ordering::SeqCst);
        *slot = current_reading as *const () as usize;
        let mut ignored = 0u32;
        VirtualProtect(slot.cast(), 8, old, &mut ignored);
        true
    }
}

/// `IGameInput::GetCurrentReading`: the menu's tick, then the emulator's own.
extern "system" fn current_reading(this: usize, kind: u32, device: usize, out: usize) -> i32 {
    let _ = std::panic::catch_unwind(crate::spawn::tick);
    let original = ORIGINAL.load(Ordering::Relaxed);
    // SAFETY: the function this slot held, with the game's own arguments.
    unsafe { std::mem::transmute::<usize, extern "system" fn(usize, u32, usize, usize) -> i32>(original)(this, kind, device, out) }
}

#[cfg(test)]
pub(crate) unsafe fn find_title_for_test() -> Option<usize> {
    // SAFETY: as find_title.
    unsafe { find_title() }
}

#[cfg(test)]
pub(crate) unsafe fn hook_input_for_test(base: usize) -> bool {
    // SAFETY: as hook_input.
    unsafe { hook_input(base) }
}
