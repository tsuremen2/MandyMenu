//! MandyMenu settings ported from ZiZc3's VI-Patch for the PS5 build
//! (<https://github.com/ZiZc3/VI-Patch>, weather findings by TaPiOn- and
//! idarius): first person and the weather fix. The PS5 patches are byte
//! edits; here the same game code was located in the Xbox image and the
//! behaviour rebuilt as our own code.
//!
//! Title-specific: GTA VI Xbox 1.0.2.1 only (`base` is the image
//! [`super::spawn`] has checked).

#[cfg(windows)]
use std::ffi::c_void;
#[cfg(windows)]
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
#[cfg(windows)]
use std::time::{Duration, Instant};

/// RVAs in `game_scarlett_master.exe` 1.0.2.1.
///
/// The view (first / third person) of the player on foot: a class whose
/// vtable's slot 5 is its per-frame update. Inside that update
/// (0x144224620) the game switches the view: mode 0 to 2 with
/// `VIEW_SET(view, 2)`; the PS5 patch's way back writes mode 0 and 2 for
/// the mode after it.
#[cfg(windows)]
const VIEW_VTABLE: usize = 0x65B_7D70;
#[cfg(windows)]
const VIEW_UPDATE_SLOT: usize = 5;
#[cfg(windows)]
const VIEW_UPDATE: usize = 0x422_40E0;
#[cfg(windows)]
const VIEW_SET: usize = 0x571_1080; // (view*, mode)
#[cfg(windows)]
const VIEW_MODE: usize = 0x98; // u32: 0 third person, 2 first person; u32 after it: the next mode
#[cfg(windows)]
const VIEW_BUSY: usize = 0xD0; // u8: not while set
#[cfg(windows)]
const VIEW_HELD: usize = 0xD6; // u16: not while set
#[cfg(windows)]
const FIRST_PERSON: u32 = 2;

/// The weather, as its update (0x142370F50) reads it. The PS5 fix runs at
/// that update's start: when no script, forced or overriding weather is in
/// charge, the season follows the story chapter.
#[cfg(windows)]
const WEATHER_LOCK: usize = 0xAB4_5E60; // taken around season changes
#[cfg(windows)]
const WEATHER_SCRIPTED: usize = 0xAB4_61D0; // u8: 0 none
#[cfg(windows)]
const WEATHER_FORCED: usize = 0xAB4_61E8; // i32: -1 none
#[cfg(windows)]
const WEATHER_OVERRIDE: usize = 0xAB4_61CC; // i32: negative none
#[cfg(windows)]
const SEASON_SET: usize = 0x237_0890; // (season hash, cycle hash): looked up, then made current
#[cfg(windows)]
const SEASON_NOW: usize = 0x237_08F0; // (out u32*)
#[cfg(windows)]
const CYCLE_NOW: usize = 0x237_0910; // (out u32*)
#[cfg(windows)]
const LOCK: usize = 0x4B40; // (lock*)
#[cfg(windows)]
const UNLOCK: usize = 0x4D9_DAB0; // (lock*)
#[cfg(windows)]
const PLAYER_PED: usize = 0xAB5_6E38;
/// The image's .data (with its zeroed part), where the chapter table's
/// count and entries* are looked for.
#[cfg(windows)]
const DATA: (usize, usize) = (0x67E_2000, 0x43E_C398);

/// The story's chapter flags, latest first, each with its season and that
/// season's weather cycle (the PS5 fix's table).
#[cfg(windows)]
const CHAPTERS: [(u32, u32, u32); 5] = [
    (0x9817_5B29, 0x6C51_F409, 0xB0F3_4E0C),
    (0x47B0_3A5C, 0x91F6_D955, 0xE402_EEEA),
    (0x35C1_167E, 0x6A4F_DBC9, 0x6F9D_6D8A),
    (0x63F7_F2EB, 0x6A4F_DBC9, 0x011C_FBC6),
    (0x0161_2DBB, 0x3EAC_282A, 0xD74C_17E3),
];

/// The weather fix (the setting).
pub static WEATHER_FIX: AtomicBool = AtomicBool::new(false);

/// Where the chapter flags' table is (its count; entries* 8 bytes on): 0
/// not looked for yet, `usize::MAX` being looked for.
static CHAPTER_TABLE: AtomicUsize = AtomicUsize::new(0);

#[cfg(windows)]
static VIEW_ORIGINAL: AtomicUsize = AtomicUsize::new(0);
#[cfg(windows)]
static VIEW_SWITCH: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn VirtualProtect(at: *mut c_void, size: usize, protect: u32, old: *mut u32) -> i32;
    fn ReadProcessMemory(process: isize, at: *const c_void, to: *mut c_void, size: usize, read: *mut usize) -> i32;
}

/// `n` bytes at `at` of our own process, or `None` where they cannot be
/// read (so a stale pointer fails instead of faulting).
#[cfg(windows)]
fn read(at: usize, n: usize) -> Option<Vec<u8>> {
    let mut out = vec![0u8; n];
    let mut got = 0usize;
    // SAFETY: the copy is checked by the system; `out` holds `n` bytes.
    let ok = unsafe { ReadProcessMemory(-1, at as *const c_void, out.as_mut_ptr().cast(), n, &mut got) };
    (ok != 0 && got == n).then_some(out)
}

#[cfg(windows)]
fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

#[cfg(windows)]
fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

// ---- settings file ---------------------------------------------------------

/// `<VICTORY_SPAWN_DATA>/settings.txt`, `name=0|1` a line.
fn settings_path() -> Option<std::path::PathBuf> {
    std::env::var_os("VICTORY_SPAWN_DATA").map(|folder| std::path::Path::new(&folder).join("settings.txt"))
}

/// The saved settings, read once at the menu's start.
pub fn load_settings() {
    let Some(path) = settings_path() else { return };
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    for line in text.lines() {
        if let Some((name, value)) = line.split_once('=')
            && name.trim().eq_ignore_ascii_case("weather fix")
        {
            WEATHER_FIX.store(value.trim() == "1", Ordering::Relaxed);
        }
    }
    tracing::info!(weather_fix = WEATHER_FIX.load(Ordering::Relaxed), "vipatch: settings read");
}

fn save_settings() {
    let Some(path) = settings_path() else { return };
    let text = format!("weather fix={}\n", u8::from(WEATHER_FIX.load(Ordering::Relaxed)));
    if let Err(error) = std::fs::write(&path, text) {
        tracing::warn!(path = %path.display(), %error, "vipatch: settings not saved");
    }
}

/// The weather fix on or off (kept for the next start). Says what happened.
pub fn set_weather_fix(on: bool) -> String {
    WEATHER_FIX.store(on, Ordering::Relaxed);
    save_settings();
    if on { "WEATHER FIX ON".to_owned() } else { "WEATHER FIX OFF".to_owned() }
}

// ---- first person ----------------------------------------------------------

/// Makes the view class's update come through [`view_update`]. `false`: left
/// as it was (the slot is not the expected update).
///
/// # Safety
/// `base` is the checked title image.
#[cfg(windows)]
pub unsafe fn hook_view(base: usize) -> bool {
    unsafe {
        let slot = (base + VIEW_VTABLE + 8 * VIEW_UPDATE_SLOT) as *mut usize;
        if *slot != base + VIEW_UPDATE {
            tracing::warn!(found = format_args!("{:#x}", *slot), "vipatch: view update not where expected, first person off");
            return false;
        }
        VIEW_ORIGINAL.store(*slot, Ordering::Relaxed);
        let mut old = 0u32;
        if VirtualProtect(slot.cast(), 8, 0x04, &mut old) == 0 {
            return false;
        }
        *slot = view_update as *const () as usize;
        let mut ignored = 0u32;
        VirtualProtect(slot.cast(), 8, old, &mut ignored);
        true
    }
}

/// Switch between first and third person at the view's next update.
pub fn switch_view() -> String {
    #[cfg(windows)]
    if VIEW_ORIGINAL.load(Ordering::Relaxed) != 0 {
        VIEW_SWITCH.store(true, Ordering::Relaxed);
        return "SWITCHING VIEW".to_owned();
    }
    "NO VIEW HOOK".to_owned()
}

/// The view's update, on the game's thread: a switch asked for is done
/// first, as the game does its own (the PS5 patch's way back for first
/// person), then the update as it was.
#[cfg(windows)]
extern "system" fn view_update(view: usize, a: usize, b: usize, c: usize) -> usize {
    // SAFETY: the game's own view object, on its thread; the original is the update.
    unsafe {
        if VIEW_SWITCH.load(Ordering::Relaxed)
            && *((view + VIEW_BUSY) as *const u8) == 0
            && *((view + VIEW_HELD) as *const u16) == 0
            && VIEW_SWITCH.swap(false, Ordering::Relaxed)
        {
            let mode = *((view + VIEW_MODE) as *const u32);
            let base = VIEW_ORIGINAL.load(Ordering::Relaxed) - VIEW_UPDATE;
            if mode == 0 {
                std::mem::transmute::<usize, unsafe extern "system" fn(usize, u32)>(base + VIEW_SET)(view, FIRST_PERSON);
            } else if mode == FIRST_PERSON {
                *((view + VIEW_MODE) as *mut u64) = u64::from(FIRST_PERSON) << 32;
            }
            tracing::info!(view = format_args!("{view:#x}"), mode, "vipatch: view switched");
        }
        std::mem::transmute::<usize, unsafe extern "system" fn(usize, usize, usize, usize) -> usize>(
            VIEW_ORIGINAL.load(Ordering::Relaxed),
        )(view, a, b, c)
    }
}

// ---- weather fix -----------------------------------------------------------

#[cfg(windows)]
struct Weather {
    next: Instant,
    /// Season changes asked for in a row that did not take.
    failed: u32,
    said: Option<(u32, u32)>,
}

#[cfg(windows)]
static WEATHER: Mutex<Option<Weather>> = Mutex::new(None);

/// The weather fix's step, on the menu's tick (a title thread): every two
/// seconds, the chapter's season made current unless the weather is held.
///
/// # Safety
/// `base` is the checked title image.
#[cfg(windows)]
pub unsafe fn weather_step(base: usize) {
    if !WEATHER_FIX.load(Ordering::Relaxed) {
        return;
    }
    let Ok(mut weather) = WEATHER.try_lock() else { return };
    let weather = weather.get_or_insert_with(|| Weather { next: Instant::now(), failed: 0, said: None });
    if Instant::now() < weather.next {
        return;
    }
    weather.next = Instant::now() + Duration::from_secs(2);
    unsafe {
        if *((base + PLAYER_PED) as *const usize) == 0 {
            return;
        }
        let table = CHAPTER_TABLE.load(Ordering::Relaxed);
        if table == 0 {
            if CHAPTER_TABLE.compare_exchange(0, usize::MAX, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                std::thread::spawn(move || find_chapter_table(base));
            }
            return;
        }
        if table == usize::MAX {
            return;
        }
        if *((base + WEATHER_SCRIPTED) as *const u8) != 0
            || *((base + WEATHER_FORCED) as *const i32) != -1
            || *((base + WEATHER_OVERRIDE) as *const i32) >= 0
        {
            return;
        }
        let Some(&(_, season, cycle)) = CHAPTERS.iter().find(|(key, ..)| chapter_reached(table, *key)) else { return };
        let (mut season_now, mut cycle_now) = (0u32, 0u32);
        std::mem::transmute::<usize, unsafe extern "system" fn(*mut u32)>(base + SEASON_NOW)(&mut season_now);
        std::mem::transmute::<usize, unsafe extern "system" fn(*mut u32)>(base + CYCLE_NOW)(&mut cycle_now);
        if (season_now, cycle_now) == (season, cycle) {
            weather.failed = 0;
            return;
        }
        if weather.failed >= 3 {
            return;
        }
        let lock = base + WEATHER_LOCK;
        std::mem::transmute::<usize, unsafe extern "system" fn(usize)>(base + LOCK)(lock);
        std::mem::transmute::<usize, unsafe extern "system" fn(u32, u32)>(base + SEASON_SET)(season, cycle);
        std::mem::transmute::<usize, unsafe extern "system" fn(usize)>(base + UNLOCK)(lock);
        let (mut season_after, mut cycle_after) = (0u32, 0u32);
        std::mem::transmute::<usize, unsafe extern "system" fn(*mut u32)>(base + SEASON_NOW)(&mut season_after);
        std::mem::transmute::<usize, unsafe extern "system" fn(*mut u32)>(base + CYCLE_NOW)(&mut cycle_after);
        let took = (season_after, cycle_after) == (season, cycle);
        weather.failed = if took { 0 } else { weather.failed + 1 };
        if weather.said != Some((season_now, cycle_now)) || !took {
            weather.said = Some((season_now, cycle_now));
            tracing::info!(
                from = format_args!("{season_now:08x}/{cycle_now:08x}"),
                to = format_args!("{season:08x}/{cycle:08x}"),
                took,
                "vipatch: chapter season set"
            );
        }
    }
}

/// Whether `key` is in the chapter table at `table` (count u32, entries* at
/// +8; 12-byte entries keyed at +0, 0 empty).
#[cfg(windows)]
fn chapter_reached(table: usize, key: u32) -> bool {
    let Some(head) = read(table, 16) else { return false };
    let (count, entries) = (u32_at(&head, 0) as usize, u64_at(&head, 8) as usize);
    if !count.is_power_of_two() || count > 1 << 16 {
        return false;
    }
    let mask = count - 1;
    let mut i = key as usize & mask;
    for _ in 0..count {
        let Some(entry) = read(entries + 12 * i, 4) else { return false };
        match u32_at(&entry, 0) {
            0 => return false,
            k if k == key => return true,
            _ => i = (i + 1) & mask,
        }
    }
    false
}

/// Looks through the image's data for the chapter table: a power-of-two
/// count, then entries* that hold one of the chapter keys. On a thread of
/// our own (reads only, each checked).
#[cfg(windows)]
fn find_chapter_table(base: usize) {
    let started = Instant::now();
    let (start, size) = (base + DATA.0, DATA.1);
    let mut found = Vec::new();
    let mut probes = 0u32;
    const CHUNK: usize = 1 << 20;
    let mut at = start;
    while at < start + size && found.len() < 4 {
        let n = CHUNK.min(start + size - at) + 16;
        let Some(chunk) = read(at, n).or_else(|| read(at, n - 16)) else {
            at += CHUNK;
            continue;
        };
        let mut i = 0;
        while i + 16 <= chunk.len() {
            let count = u32_at(&chunk, i) as usize;
            let entries = u64_at(&chunk, i + 8) as usize;
            if count.is_power_of_two() && (16..=1 << 16).contains(&count) && (0x10000..0x7FFF_FFFF_0000).contains(&entries) && entries % 4 == 0 {
                probes += 1;
                if let Some(all) = read(entries, 12 * count) {
                    let holds = (0..count).any(|e| CHAPTERS.iter().any(|(key, ..)| u32_at(&all, 12 * e) == *key));
                    if holds {
                        found.push(at + i);
                    }
                }
            }
            i += 8;
        }
        at += CHUNK;
    }
    let rvas: Vec<String> = found.iter().map(|a| format!("{:#x}", a - base)).collect();
    tracing::info!(found = ?rvas, probes, ms = started.elapsed().as_millis() as u64, "vipatch: chapter table search");
    match found.first() {
        Some(&table) => CHAPTER_TABLE.store(table, Ordering::Relaxed),
        // Looked for again in a minute (the flags come with the story).
        None => {
            std::thread::sleep(Duration::from_secs(60));
            CHAPTER_TABLE.store(0, Ordering::Relaxed);
        }
    }
}
