//! MandyMenu, enabled with `VICTORY_SPAWN=1`: player health, god mode and
//! wanted level; becoming the nearest ped or a copy (never a story ped:
//! one a script owns, or a protagonist); Jason and Lucia; vehicles, items,
//! teleports, places by category, weather and time; credits. Developed by
//! Tsuremen.
//! Also off unless set: `VICTORY_BENCH_SETUP`, the same scene every run
//! with nobody at the keys (see [`Bench`]).
//!
//! Title-specific: GTA VI Xbox 1.0.2.1 only. The image is checked first (the
//! cheat table must point at the expected handlers), anything else turns the
//! feature off. All title calls happen on the title thread that reads input
//! (`tick` is called from `current_reading`), never from ours.
//!
//! `VICTORY_SPAWN_DATA=<folder>` holds `vehicles.txt` (one model name per
//! line), `locations.txt` (`category|name|x|y|z`) and `items.txt`
//! (`hex hash|name`). Empty lines and `#` comments are ignored.
//! `VICTORY_SPAWN_MODELS=name,name,...` replaces the vehicle model list.
//!
//! Keys while our window has focus: F5 opens/closes the menu, PageUp /
//! PageDown move up/down, Home/End go to the first/last item, Delete
//! chooses, and Insert goes back. (None of them is on the emulator's
//! keyboard stand-in pad.)
//!
//! Release build with the menu box:
//! `cargo build --locked --release -p victory --features menu`.
//!
//! The approach (call the cheat's spawn function with a 64-bit model hash,
//! after REQUEST_MODEL / HAS_MODEL_LOADED) and the hash scheme follow XeMo's
//! published research on the PS5 build:
//! <https://github.com/OnlyMoisties/basic-menu-src>,
//! <https://github.com/OnlyMoisties/gta6-native-db>. Addresses below were
//! located in the Xbox image; the code here is our own.

use std::ffi::c_void;
use std::sync::atomic::Ordering;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// RVAs in `game_scarlett_master.exe` 1.0.2.1.
const CHEAT_TABLE: usize = 0x63B_6D10; // 16 function pointers
const CHEAT_8: usize = 0x301_3300; // first vehicle cheat (table slot 8)
const CHEAT_15: usize = 0x301_3470; // last vehicle cheat (table slot 15)
const SPAWN_VEHICLE: usize = 0x301_1D30; // (u64 model hash)
const LAST_SPAWNED: usize = 0x6A9_3230; // u32 handle: the cheat's vehicle, deleted by the next spawn
/// The cheat table's own effects (slots 2, 3, 4, 6), each `()`.
const CHEAT_HEAL: usize = 0x301_19E0; // health, armour, the vehicle's parts
const CHEAT_WANTED_UP: usize = 0x301_1BC0;
const CHEAT_WANTED_DOWN: usize = 0x301_1C00;
const CHEAT_WEATHER: usize = 0x301_1CB0; // the next weather
const CLOCK_SET: usize = 0x301_39E0; // (hour, minute, second); a time already past is tomorrow's
const CLOCK_HOUR: usize = 0xAB5_CDD0; // i32
const PLAYER_REF: usize = 0x517_2940; // (out [u64; 2]): the player ped's script reference
const SET_ENTITY_INVINCIBLE: usize = 0x3C1_4370; // native handler (entity, toggle)
const SET_PLAYER_WANTED_LEVEL: usize = 0x3E9_1DB0; // native handler (entity, level)
const SET_MAX_WANTED_LEVEL: usize = 0x3E9_0B70; // native handler (level, at most 6)
const ENTITY_MODEL: usize = 0x20; // an entity's model*
const MODEL_HASH: usize = 0x60; // a model's own hash
/// Entity pools by kind (a handle's bits 17..22; its low 17 bits the slot,
/// the rest the slot's generation), as the handle look-up (0x144DD0BD0)
/// reads them: entities* +0, their size +8, how many +0xC, a u32 a slot at
/// +0x28 that has all bits of the mask at +0x30 while the slot is in use.
const POOLS: usize = 0xABB_E7C0;
const ENTITY_HANDLE: usize = 0x9C;
/// Giving an item, as the give native (0x338DA2FB7665FB50) gets there:
/// (out u32*, ped*, item, how (0: the table's default), u8, u8, three
/// callback blocks*). The blocks hold function pointers the give calls:
/// the first one's at +0x58 after it has checked the inventory's id and
/// before it makes the item (so the id can be put back there).
const GIVE: usize = 0x4D_D290;
const GIVE_FAILED: usize = 0xAB3_CD80; // u32: what `out` gets when nothing was given
/// The items that can be given: rows* (count u16 at +8) of 24 bytes sorted by hash (+0).
const GIVE_TABLE: usize = 0xAA5_52A8;
const INVENTORY_OF: usize = 0x50A_B0D0; // (u32 handle) -> component*; its id is read by its second virtual
const INVENTORY_ID_OK: usize = 0x4D_D0A0; // (component*) -> bool: the give's own check
/// An inventory id that check passes without the online inventory (the
/// check compares with it outright).
const OFFLINE_ID: u32 = 0xC000_0001;
const CLOCK_PUT: usize = 0x1AB_9B20; // (hour, minute, second): `CLOCK_SET` without its day roll
const CLOCK_MINUTE: usize = 0xAB5_CDD4; // i32
const WEATHER_INDEX: usize = 0x1CD_5210; // (u32 name hash) -> index
const WEATHER_COUNT: usize = 0xAB4_5E80; // u32
const WEATHER_NOW: usize = 0x237_0C10; // (index, 0): what the weather native's "now" form calls
const WEATHER_TIMERS: [usize; 2] = [0xAB4_622C, 0xAB4_6220]; // u32 each, zeroed by that native
/// The title's own "the player is this ped now", as its change-player
/// native's inner (0x14451BC50) reaches it: (player info*, ped*, u8, u8,
/// u8) -> bool, with the info from `PLAYER_INFO` (). It hands things over
/// from the ped the player was (0x141EBA830(old, new, ..)) and makes the
/// new one the local player (0x1456FACA0 -> 0x1456FAD00).
const PLAYER_BECOMES: usize = 0x284_A940;
const PLAYER_INFO: usize = 0x550_6990;
/// A native handler the title's scripts call all the time (PLAYER_PED_ID,
/// 0x6471F11FF69D8A77), patched to come through us first: inside it we are
/// on a script's thread with that script current, which natives like
/// CLONE_PED want. Its first 14 bytes (whole instructions, none relative):
const SCRIPT_HOOK: usize = 0x450_4480;
const SCRIPT_HOOK_BYTES: [u8; 14] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x30, 0x83, 0x79, 0x10, 0x00, 0x48, 0x89, 0xCE];
const PLAYER_PED: usize = 0xAB5_6E38; // ped*: what PLAYER_PED_ID makes its reference of
const SCRIPT_LOCK: usize = 0xAAD_44E0; // every native handler holds it
const LOCK: usize = 0x4B40; // (lock*)
const UNLOCK: usize = 0x4D9_DAB0; // (lock*)
/// An entity's virtual "set matrix" (entity*, matrix*, 1, 1, 0), as the
/// spawn's own callback places its vehicle. Entities keep the matrix at
/// +0x40: right, forward, up, position rows; the position's x and y count
/// from a 32 m sector, whose two i16 numbers sit in the row's last 4 bytes.
const VT_SET_MATRIX: usize = 0x170;
const SECTOR: f32 = 32.0;
const REQUEST_MODEL: usize = 0x446_1060; // native handler
/// (Reads the calling thread's script: only for a script's thread.)
const HAS_MODEL_LOADED: usize = 0x446_1000; // native handler
/// How long a requested model is given to stream in before the spawn.
const LOAD_TIME: Duration = Duration::from_secs(3);

/// Without a data folder: the two models the title's own cheat handlers name.
const DEFAULT_MODELS: &str = "jetmax,annihilator";

/// A named place to teleport to.
struct Place {
    category: String,
    name: String,
    at: [f32; 3],
}

/// The lines of `<VICTORY_SPAWN_DATA>/<file>` that are not empty or `#` comments.
/// The folder is the user's own (outside the repository): `vehicles.txt` one
/// model name a line, `locations.txt` `category|name|x|y|z`.
fn data_lines(file: &str) -> Vec<String> {
    let Some(folder) = std::env::var_os("VICTORY_SPAWN_DATA") else { return Vec::new() };
    let path = std::path::Path::new(&folder).join(file);
    match std::fs::read_to_string(&path) {
        Ok(text) => text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(str::to_owned).collect(),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "spawn: data file not read");
            Vec::new()
        }
    }
}

fn parse_place(line: &str) -> Option<Place> {
    let mut parts = line.split('|');
    let (category, name) = (parts.next()?.trim().to_owned(), parts.next()?.trim().to_owned());
    let mut number = || parts.next()?.trim().parse::<f32>().ok().filter(|v| v.is_finite());
    Some(Place { category, name, at: [number()?, number()?, number()?] })
}

/// What a native handler takes.
#[repr(C)]
struct NativeCall {
    args: *mut u64,
    result: *mut u64,
    count: i32,
}

type Native = unsafe extern "system" fn(*mut NativeCall);
type Spawn = unsafe extern "system" fn(u64);

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn RtlCaptureStackBackTrace(skip: u32, count: u32, out: *mut *mut c_void, hash: *mut u32) -> u16;
    fn RtlPcToFileHeader(pc: *const c_void, base: *mut *mut c_void) -> *mut c_void;
}
#[cfg(windows)]
#[link(name = "user32")]
unsafe extern "system" {
    fn GetAsyncKeyState(vk: i32) -> i16;
}

/// MurmurHash3 x64_128, seed 0: the low 64 bits, of the lower-case name.
pub fn model_hash(name: &str) -> u64 {
    const C1: u64 = 0x87c3_7b91_1142_53d5;
    const C2: u64 = 0x4cf5_ad43_2745_937f;
    let fmix = |mut k: u64| {
        k ^= k >> 33;
        k = k.wrapping_mul(0xff51_afd7_ed55_8ccd);
        k ^= k >> 33;
        k = k.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        k ^ (k >> 33)
    };
    let data = name.to_ascii_lowercase().into_bytes();
    let (mut h1, mut h2) = (0u64, 0u64);
    let mut blocks = data.chunks_exact(16);
    for block in &mut blocks {
        let k1 = u64::from_le_bytes(block[..8].try_into().unwrap());
        let k2 = u64::from_le_bytes(block[8..].try_into().unwrap());
        h1 ^= k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        h1 = h1.rotate_left(27).wrapping_add(h2).wrapping_mul(5).wrapping_add(0x52dc_e729);
        h2 ^= k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
        h2 = h2.rotate_left(31).wrapping_add(h1).wrapping_mul(5).wrapping_add(0x3849_5ab5);
    }
    let tail = blocks.remainder();
    let mut padded = [0u8; 16];
    padded[..tail.len()].copy_from_slice(tail);
    let k1 = u64::from_le_bytes(padded[..8].try_into().unwrap());
    let k2 = u64::from_le_bytes(padded[8..].try_into().unwrap());
    if tail.len() > 8 {
        h2 ^= k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
    }
    if !tail.is_empty() {
        h1 ^= k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
    }
    h1 ^= data.len() as u64;
    h2 ^= data.len() as u64;
    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);
    h1 = fmix(h1);
    h2 = fmix(h2);
    h1.wrapping_add(h2)
}

enum Phase {
    Idle,
    Loading { hash: u64, model: usize, since: Instant },
}

struct State {
    /// Title image base once checked; `Some(0)`: wrong image, feature off.
    base: Option<usize>,
    models: Vec<String>,
    places: Vec<Place>,
    /// The places' categories: name, first place, how many.
    categories: Vec<(String, usize, usize)>,
    held: [bool; 7],
    open: bool,
    /// The menus gone into, each with its chosen item; the last is shown.
    stack: Vec<(Screen, usize)>,
    saved: Option<[f32; 3]>,
    bench: BenchState,
    items: Vec<(u32, String)>,
    /// Names for item hashes, from the data folder.
    item_names: Vec<(u32, String)>,
    note: String,
    phase: Phase,
    last: Instant,
}

/// Runs of places with the same category, in the list's order.
fn categories(places: &[Place]) -> Vec<(String, usize, usize)> {
    let mut all: Vec<(String, usize, usize)> = Vec::new();
    for (i, place) in places.iter().enumerate() {
        match all.last_mut() {
            Some(last) if last.0 == place.category => last.2 += 1,
            _ => all.push((place.category.clone(), i, 1)),
        }
    }
    all
}

/// The menu and its keys (`VICTORY_SPAWN=1`).
static MENU_ON: LazyLock<bool> = LazyLock::new(|| std::env::var_os("VICTORY_SPAWN").is_some_and(|v| v == "1"));

/// A scene set up without anyone at the keys (`VICTORY_BENCH_SETUP`).
static BENCH: LazyLock<Option<Bench>> = LazyLock::new(|| {
    let text = std::env::var("VICTORY_BENCH_SETUP").ok()?;
    let bench = Bench::parse(&text);
    if bench.is_none() {
        tracing::warn!(text, "spawn: VICTORY_BENCH_SETUP not understood, ignored");
    }
    bench
});

static ENABLED: LazyLock<bool> = LazyLock::new(|| *MENU_ON || BENCH.is_some());

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| {
    let list = std::env::var("VICTORY_SPAWN_MODELS").unwrap_or_else(|_| {
        let file = data_lines("vehicles.txt");
        if file.is_empty() { DEFAULT_MODELS.into() } else { file.join(",") }
    });
    let places: Vec<Place> = data_lines("locations.txt").iter().filter_map(|l| parse_place(l)).collect();
    Mutex::new(State {
        base: None,
        models: list.split(',').map(|m| m.trim().to_owned()).filter(|m| !m.is_empty()).collect(),
        categories: categories(&places),
        places,
        held: [false; 7],
        open: false,
        stack: vec![(Screen::Main, 0)],
        saved: None,
        bench: BenchState::default(),
        items: Vec::new(),
        item_names: data_lines("items.txt")
            .iter()
            .filter_map(|l| l.split_once('|'))
            .filter_map(|(hash, name)| Some((u32::from_str_radix(hash.trim(), 16).ok()?, name.trim().to_owned())))
            .collect(),
        note: String::new(),
        phase: Phase::Idle,
        last: Instant::now(),
    })
});

/// The image our caller's caller lives in, if it is the expected title build.
#[cfg(windows)]
#[inline(never)]
fn title_base() -> usize {
    let mut frames = [std::ptr::null_mut::<c_void>(); 8];
    // SAFETY: plain queries on our own stack and loaded images.
    unsafe {
        let n = RtlCaptureStackBackTrace(0, 8, frames.as_mut_ptr(), std::ptr::null_mut());
        for &pc in &frames[..usize::from(n)] {
            let mut base = std::ptr::null_mut();
            if RtlPcToFileHeader(pc, &mut base).is_null() {
                continue;
            }
            let base = base as usize;
            // Size of image from the PE header, then the cheat table check.
            let pe = base + (*((base + 0x3c) as *const u32)) as usize;
            let size = *((pe + 0x50) as *const u32) as usize;
            if size < CHEAT_TABLE + 16 * 8 {
                continue;
            }
            let table = (base + CHEAT_TABLE) as *const usize;
            if *table.add(8) == base + CHEAT_8 && *table.add(15) == base + CHEAT_15 {
                return base;
            }
        }
    }
    0
}

/// Called on every title input read. Cheap when off.
#[cfg(windows)]
pub fn tick() {
    if !*ENABLED {
        return;
    }
    let Ok(mut state) = STATE.try_lock() else { return };
    let base = match state.base {
        Some(base) => base,
        None => {
            let base = title_base();
            state.base = Some(base);
            if base == 0 {
                tracing::warn!("spawn: not the expected title build, hotkeys off");
            } else {
                tracing::info!(
                    models = state.models.len(),
                    places = state.places.len(),
                    menu = *MENU_ON,
                    bench = BENCH.is_some(),
                    "spawn: MandyMenu on (F5, PageUp/PageDown move, Delete choose, Insert back)"
                );
            }
            base
        }
    };
    if base == 0 {
        return;
    }
    // The title reads input from whichever of its worker threads runs the
    // job (seen: a different one every half second or so), so any of them
    // will do; the lock above keeps it to one at a time.
    if state.last.elapsed() < Duration::from_millis(30) {
        return;
    }
    state.last = Instant::now();
    // Key edges: Delete choose, PageUp up, PageDown down, F5 menu, Insert back,
    // Home, End.
    let focused = super::gameinput::window_focused();
    let mut pressed = [false; 7];
    for (i, vk) in [0x2E, 0x21, 0x22, 0x74, 0x2D, 0x24, 0x23].into_iter().enumerate() {
        // SAFETY: plain query.
        let down = *MENU_ON && focused && unsafe { GetAsyncKeyState(vk) } < 0;
        pressed[i] = down && !state.held[i];
        state.held[i] = down;
    }
    if *MENU_ON && !SCRIPT.tried.swap(true, Ordering::Relaxed) {
        // SAFETY: the checked title image.
        unsafe { hook_scripts(base) };
    }
    if let Some(said) = SCRIPT.said.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
        state.note = said;
    }
    if let Some(bench) = &*BENCH {
        // SAFETY: the checked title image, on a title thread.
        unsafe { bench.step(base, &mut state.bench) };
    }
    if pressed[3] {
        state.open = !state.open;
        tracing::info!(open = state.open, "spawn: menu");
    }
    let mut chosen = None;
    if state.open {
        let state = &mut *state;
        let lists = Lists { models: &state.models, items: &state.items, places: &state.places, categories: &state.categories };
        let (screen, cursor) = *state.stack.last().unwrap();
        let items = count(screen, &lists).max(1);
        let step = match pressed {
            [_, true, ..] => items - 1,
            [_, _, true, ..] => 1,
            [_, _, _, _, _, true, _] => items - cursor,
            [_, _, _, _, _, _, true] => items - 1 - cursor,
            _ => 0,
        };
        state.stack.last_mut().unwrap().1 = (cursor + step) % items;
        if pressed[4] {
            // Back; out of the first menu: closed.
            if state.stack.len() > 1 {
                state.stack.pop();
            } else {
                state.open = false;
            }
        } else if pressed[0] {
            match item(screen, cursor, &lists).1 {
                Choice::Open(next) => {
                    if next == Screen::Items {
                        // The title's own table, named where a name is known.
                        // SAFETY: as above.
                        let hashes = unsafe { give_table(base) };
                        state.items = hashes
                            .iter()
                            .map(|&hash| {
                                let name = state.item_names.iter().find(|(h, _)| *h == hash).map(|(_, name)| name.clone());
                                (hash, name.unwrap_or_else(|| format!("ITEM {hash:08X}")))
                            })
                            .collect();
                        // Named ones first.
                        state.items.sort_by_key(|(_, name)| (name.starts_with("ITEM "), name.clone()));
                    }
                    state.stack.push((next, 0));
                }
                choice => chosen = Some(choice),
            }
        }
    }

    match chosen {
        Some(Choice::Spawn(model)) if matches!(state.phase, Phase::Idle) => {
            let name = state.models[model].clone();
            let hash = model_hash(&name);
            tracing::info!(model = %name, hash = format_args!("{hash:#018x}"), "spawn: requesting model");
            let mut args = [hash, 0, 0, 0];
            let mut result = [0u64; 4];
            let mut call = NativeCall { args: args.as_mut_ptr(), result: result.as_mut_ptr(), count: 1 };
            // SAFETY: a handler of the checked title image, on a title thread.
            unsafe { std::mem::transmute::<usize, Native>(base + REQUEST_MODEL)(&mut call) };
            state.note = format!("LOADING {name}");
            state.phase = Phase::Loading { hash, model, since: Instant::now() };
        }
        Some(Choice::Spawn(_)) => state.note = "STILL LOADING THE LAST ONE".to_owned(),
        Some(Choice::Give(i)) => {
            let (hash, name) = state.items[i].clone();
            // SAFETY: the checked title image, on a title thread.
            let done = unsafe { give(base, hash) };
            tracing::info!(item = %name, hash = format_args!("{hash:#x}"), result = %done, "spawn: give item");
            state.note = done;
        }
        Some(Choice::BecomeProtagonist(model)) => {
            state.note = if SCRIPT.hooked.load(Ordering::Relaxed) {
                // SAFETY: the checked title image, on a title thread.
                unsafe {
                    let player = *((base + PLAYER_PED) as *const usize);
                    if player == 0 {
                        "NO PLAYER YET".to_owned()
                    } else {
                        let mut args = [model, 0, 0, 0];
                        let mut result = [0u64; 4];
                        let mut call = NativeCall { args: args.as_mut_ptr(), result: result.as_mut_ptr(), count: 1 };
                        std::mem::transmute::<usize, Native>(base + REQUEST_MODEL)(&mut call);
                        // The title's own script makes the spare protagonist.
                        *WANTED.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(model);
                        let here = position(player);
                        *SCRIPT.awaited.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Awaited {
                            // Both fixed characters are protagonists (spare == true):
                            // an existing spare or the next one made can be used.
                            before: Vec::new(),
                            model,
                            at: here,
                            player_at: here,
                            since: Instant::now(),
                            looked: Instant::now(),
                            anywhere: true,
                            found: None,
                        });
                        "ASKED. WAITING FOR THE GAME".to_owned()
                    }
                }
            } else {
                "NO SCRIPT HOOK".to_owned()
            };
            tracing::info!(model = format_args!("{model:016x}"), result = %state.note, "spawn: character requested");
        }
        Some(Choice::Go(goal)) => {
            // SAFETY: the checked title image, on a title thread.
            let done = unsafe { teleport(base, goal, &mut state.saved) };
            tracing::info!(?goal, result = %done, "spawn: teleport");
            state.note = done;
        }
        Some(choice) => {
            // SAFETY: as above.
            let done = unsafe { act(base, choice) };
            tracing::info!(?choice, result = %done, "spawn: done");
            state.note = done;
        }
        None => {}
    }

    if let Phase::Loading { hash, model, since } = state.phase {
        // HAS_MODEL_LOADED reads the calling thread's current script
        // (thread-local +0x1478) and faults without one, as on an input
        // worker: the model gets a fixed time to stream in instead.
        if since.elapsed() > LOAD_TIME {
            // SAFETY: as above.
            unsafe {
                // (No handle: the spawn leaves the vehicle before this one be.)
                *((base + LAST_SPAWNED) as *mut u32) |= 0x1FFFF;
                std::mem::transmute::<usize, Spawn>(base + SPAWN_VEHICLE)(hash);
            }
            state.note = format!("SPAWNED {}", state.models[model]);
            state.phase = Phase::Idle;
        }
    }

    // The box is available with either the menu or diagnostics feature.
    #[cfg(any(feature = "diagnostics", feature = "menu"))]
    victory_gpu::panel_menu(state.open.then(|| {
        let lists = Lists { models: &state.models, items: &state.items, places: &state.places, categories: &state.categories };
        let (screen, cursor) = *state.stack.last().unwrap();
        rendered(screen, cursor, &lists, &state.note)
    }));
}

/// The menu box's size in characters (the panel's `MENU_COLUMNS` and
/// `MENU_LINES`), and the items it lists at a time: the lines between the
/// brand and screen name, and the note, keys and credit.
#[cfg(any(feature = "diagnostics", feature = "menu", test))]
const COLUMNS: usize = 32;
#[cfg(any(feature = "diagnostics", feature = "menu", test))]
const LINES: usize = 15;
#[cfg(any(feature = "diagnostics", feature = "menu", test))]
const ROWS: usize = LINES - 5;

/// A menu.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Screen {
    Main,
    Player,
    Vehicles,
    /// The two protagonists.
    Characters,
    Items,
    Teleport,
    Categories,
    /// A category's places.
    Places(usize),
    World,
    Credits,
}

/// What choosing an item does.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Choice {
    Open(Screen),
    Heal,
    God(bool),
    WantedUp,
    WantedDown,
    /// The player becomes the ped nearest it (and leaves the one it was).
    BecomeNearest,
    /// The player becomes a protagonist made by the title's script.
    BecomeProtagonist(u64),
    /// The wanted level set outright.
    Wanted(u64),
    /// A model of the list.
    Spawn(usize),
    /// An item of the list.
    Give(usize),
    Go(Goal),
    NextWeather,
    /// Hours from now.
    HourBy(i32),
    HourAt(i32),
    Nothing,
}

/// The lists the menus show.
struct Lists<'a> {
    models: &'a [String],
    /// (hash, name).
    items: &'a [(u32, String)],
    places: &'a [Place],
    categories: &'a [(String, usize, usize)],
}

const MAIN: [(&str, Screen); 8] = [
    ("PLAYER", Screen::Player),
    ("CHARACTERS", Screen::Characters),
    ("VEHICLES", Screen::Vehicles),
    ("ITEMS", Screen::Items),
    ("TELEPORT", Screen::Teleport),
    ("PLACES", Screen::Categories),
    ("WORLD", Screen::World),
    ("CREDITS", Screen::Credits),
];
const PLAYER: [(&str, Choice); 7] = [
    ("HEAL AND REPAIR", Choice::Heal),
    ("GOD MODE ON", Choice::God(true)),
    ("GOD MODE OFF", Choice::God(false)),
    ("WANTED LEVEL UP", Choice::WantedUp),
    ("WANTED LEVEL DOWN", Choice::WantedDown),
    ("CLEAR WANTED LEVEL", Choice::Wanted(0)),
    ("BECOME NEAREST PED", Choice::BecomeNearest),
];
const CHARACTERS: [(&str, Choice); 2] = [
    ("JASON", Choice::BecomeProtagonist(PROTAGONISTS[0])),
    ("LUCIA", Choice::BecomeProtagonist(PROTAGONISTS[1])),
];
const TELEPORT: [(&str, Choice); 4] = [
    ("FORWARD 25 M", Choice::Go(Goal::Forward)),
    ("UP 25 M", Choice::Go(Goal::Up)),
    ("SAVE THIS SPOT", Choice::Go(Goal::Save)),
    ("GO TO SAVED SPOT", Choice::Go(Goal::Saved)),
];
/// Who made it, and whose research it builds on.
const CREDITS: [&str; 6] = [
    "MANDYMENU",
    "DEVELOPED BY TSUREMEN",
    "",
    "PS5 MENU RESEARCH - XEMO",
    "GTA6 NATIVE DB - XEMO",
    "GITHUB.COM/ONLYMOISTIES",
];
const WORLD: [(&str, Choice); 5] = [
    ("NEXT WEATHER", Choice::NextWeather),
    ("HOUR FORWARD", Choice::HourBy(1)),
    ("HOUR BACK", Choice::HourBy(-1)),
    ("NOON", Choice::HourAt(12)),
    ("MIDNIGHT", Choice::HourAt(0)),
];
#[cfg(any(feature = "diagnostics", feature = "menu", test))]
fn title(screen: Screen, lists: &Lists) -> String {
    match screen {
        Screen::Main => "XBOX MENU".to_owned(),
        Screen::Player => "PLAYER".to_owned(),
        Screen::Vehicles => "VEHICLES".to_owned(),
        Screen::Characters => "CHARACTERS".to_owned(),
        Screen::Items => "ITEMS".to_owned(),
        Screen::Teleport => "TELEPORT".to_owned(),
        Screen::Categories => "PLACES".to_owned(),
        Screen::Places(category) => lists.categories.get(category).map_or(String::new(), |c| c.0.to_uppercase()),
        Screen::World => "WORLD".to_owned(),
        Screen::Credits => "CREDITS".to_owned(),
    }
}

fn count(screen: Screen, lists: &Lists) -> usize {
    match screen {
        Screen::Main => MAIN.len(),
        Screen::Player => PLAYER.len(),
        Screen::Vehicles => lists.models.len(),
        Screen::Characters => CHARACTERS.len(),
        Screen::Items => lists.items.len(),
        Screen::Teleport => TELEPORT.len(),
        Screen::Categories => lists.categories.len(),
        Screen::Places(category) => lists.categories.get(category).map_or(0, |c| c.2),
        Screen::World => WORLD.len(),
        Screen::Credits => CREDITS.len(),
    }
}

/// Item `i` of a menu: its name and what it does.
fn item(screen: Screen, i: usize, lists: &Lists) -> (String, Choice) {
    let fixed = |list: &[(&str, Choice)]| list.get(i).map(|&(name, choice)| (name.to_owned(), choice));
    let found = match screen {
        Screen::Main => MAIN.get(i).map(|&(name, next)| (name.to_owned(), Choice::Open(next))),
        Screen::Player => fixed(&PLAYER),
        Screen::Vehicles => lists.models.get(i).map(|name| (name.to_uppercase(), Choice::Spawn(i))),
        Screen::Characters => fixed(&CHARACTERS),
        Screen::Items => lists.items.get(i).map(|(_, name)| (name.to_uppercase(), Choice::Give(i))),
        Screen::Teleport => fixed(&TELEPORT),
        Screen::Categories => lists
            .categories
            .get(i)
            .map(|(name, _, n)| (format!("{} {n}", name.to_uppercase()), Choice::Open(Screen::Places(i)))),
        Screen::Places(category) => lists
            .categories
            .get(category)
            .filter(|c| i < c.2)
            .and_then(|c| lists.places.get(c.1 + i))
            .map(|place| (place.name.to_uppercase(), Choice::Go(Goal::Spot(place.at)))),
        Screen::World => fixed(&WORLD),
        Screen::Credits => CREDITS.get(i).map(|&line| (line.to_owned(), Choice::Nothing)),
    };
    found.unwrap_or((String::new(), Choice::Nothing))
}

/// A menu's text for the box, and the line of the chosen item: the brand,
/// the screen's name, a page of items (one that opens a menu ends in `>`),
/// the last thing done, the keys with where in the list, and the credit.
#[cfg(any(feature = "diagnostics", feature = "menu", test))]
fn rendered(screen: Screen, cursor: usize, lists: &Lists, note: &str) -> (Vec<String>, usize) {
    let clip = |text: &str, n: usize| text.chars().take(n).collect::<String>();
    let items = count(screen, lists);
    let first = cursor - cursor % ROWS;
    let mut lines = vec!["MANDYMENU".to_owned(), clip(&title(screen, lists), COLUMNS)];
    for i in first..first + ROWS {
        lines.push(if i < items {
            let (name, choice) = item(screen, i, lists);
            if matches!(choice, Choice::Open(_)) {
                format!("{:<width$}>", clip(&name, COLUMNS - 2), width = COLUMNS - 1)
            } else {
                clip(&name, COLUMNS)
            }
        } else {
            String::new()
        });
    }
    lines.push(clip(note, COLUMNS));
    let at = format!("{}/{}", if items == 0 { 0 } else { cursor + 1 }, items);
    let keys = if "DEL SELECT  INS BACK".len() + 1 + at.len() <= COLUMNS { "DEL SELECT  INS BACK" } else { "DEL OK  INS BACK" };
    lines.push(format!("{keys}{at:>width$}", width = COLUMNS - keys.len()));
    lines.push("DEVELOPED BY TSUREMEN".to_owned());
    (lines, 2 + cursor - first)
}

/// Does a choice that is neither a menu, a spawn nor a teleport. Says what
/// happened.
///
/// # Safety
/// `base` is the checked title image, and this is one of its threads.
#[cfg(windows)]
unsafe fn act(base: usize, choice: Choice) -> String {
    unsafe {
        let cheat = |rva: usize, done: &str| {
            std::mem::transmute::<usize, unsafe extern "system" fn()>(base + rva)();
            done.to_owned()
        };
        let hour = |to: i32| {
            std::mem::transmute::<usize, unsafe extern "system" fn(i32, i32, i32)>(base + CLOCK_SET)(to, 0, 0);
            format!("HOUR {to}")
        };
        match choice {
            Choice::Heal => cheat(CHEAT_HEAL, "HEALED AND REPAIRED"),
            Choice::WantedUp => cheat(CHEAT_WANTED_UP, "WANTED LEVEL UP"),
            Choice::WantedDown => cheat(CHEAT_WANTED_DOWN, "WANTED LEVEL DOWN"),
            Choice::NextWeather => cheat(CHEAT_WEATHER, "NEXT WEATHER"),
            Choice::HourBy(by) => hour((*((base + CLOCK_HOUR) as *const i32) + by).rem_euclid(24)),
            Choice::HourAt(at) => hour(at),
            Choice::God(_) | Choice::Wanted(_) => {
                if *((base + PLAYER_PED) as *const usize) == 0 {
                    return "NO PLAYER YET".to_owned();
                }
                let mut player = [0u64; 2];
                std::mem::transmute::<usize, unsafe extern "system" fn(*mut u64)>(base + PLAYER_REF)(player.as_mut_ptr());
                if player[0] == 0 {
                    return "NO PLAYER REFERENCE".to_owned();
                }
                let native = |rva: usize, args: &mut [u64]| {
                    let mut result = [0u64; 4];
                    let mut call = NativeCall { args: args.as_mut_ptr(), result: result.as_mut_ptr(), count: args.len() as i32 };
                    std::mem::transmute::<usize, Native>(base + rva)(&mut call);
                };
                // (An entity reference takes two argument slots.)
                match choice {
                    Choice::God(on) => {
                        native(SET_ENTITY_INVINCIBLE, &mut [player[0], player[1], u64::from(on)]);
                        format!("GOD MODE {}", if on { "ON" } else { "OFF" })
                    }
                    Choice::Wanted(level) => {
                        native(SET_PLAYER_WANTED_LEVEL, &mut [player[0], player[1], level]);
                        format!("WANTED LEVEL {level}")
                    }
                    _ => String::new(),
                }
            }
            Choice::BecomeNearest => {
                let (other, _, metres) = match nearest(base) {
                    Ok(found) => found,
                    Err(said) => return said.to_owned(),
                };
                let info = std::mem::transmute::<usize, unsafe extern "system" fn() -> usize>(base + PLAYER_INFO)();
                if info == 0 {
                    return "NO PLAYER INFO".to_owned();
                }
                let was = *((base + PLAYER_PED) as *const usize);
                let (here, there) = (position(was), position(other));
                let became = with_script_lock(base, || {
                    std::mem::transmute::<usize, unsafe extern "system" fn(usize, usize, u8, u8, u8) -> u8>(base + PLAYER_BECOMES)(info, other, 0, 0, 0)
                });
                // The two change places: the player stays where it stood, as
                // the other ped, and the body it left stands where that was.
                if became != 0 && *((base + PLAYER_PED) as *const usize) == other {
                    put(base, other, [here[0], here[1], here[2] + 0.3], Some(heading_of(was)));
                    put(base, was, [there[0], there[1], there[2] + 0.3], None);
                }
                if became != 0 { format!("BECAME PED AT {metres:.0} M") } else { format!("NOT BECOME PED AT {metres:.0} M") }
            }
            _ => String::new(),
        }
    }
}

/// Runs `f` holding the title's script lock, as its native handlers do.
///
/// # Safety
/// `base` is the checked title image, and this is one of its threads.
unsafe fn with_script_lock<T>(base: usize, f: impl FnOnce() -> T) -> T {
    unsafe {
        let lock = base + SCRIPT_LOCK;
        std::mem::transmute::<usize, unsafe extern "system" fn(usize)>(base + LOCK)(lock);
        let result = f();
        std::mem::transmute::<usize, unsafe extern "system" fn(usize)>(base + UNLOCK)(lock);
        result
    }
}

/// The hashes of the title's give table.
///
/// # Safety
/// `base` is the checked title image.
unsafe fn give_table(base: usize) -> Vec<u32> {
    unsafe {
        let rows = *((base + GIVE_TABLE) as *const usize);
        let count = *((base + GIVE_TABLE + 8) as *const u16) as usize;
        if rows == 0 {
            return Vec::new();
        }
        (0..count).map(|i| *((rows + 24 * i) as *const u32)).collect()
    }
}

/// Where the give's callback puts the inventory's own id back: (the id's
/// address, the id). 0: nothing to put back.
static PUT_BACK: Mutex<(usize, u32)> = Mutex::new((0, 0));

extern "system" fn nothing(_: usize, _: usize, _: usize) -> u64 {
    0
}

extern "system" fn put_id_back(_: usize, _: usize, _: usize) -> u64 {
    let (at, id) = *PUT_BACK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if at != 0 {
        // SAFETY: the address `give` took the id from, in the title's inventory.
        unsafe { *(at as *mut u32) = id };
    }
    0
}

/// Gives the player's ped an item of the give table. Says how far it got.
///
/// Offline the give's own check refuses the inventory's id; for the call
/// the id is one it passes, and the first callback puts the real one back
/// before the item is made, so that the item lands in the real inventory
/// (the way XeMo's menu does it on the PS5 build).
///
/// # Safety
/// `base` is the checked title image, and this is one of its threads.
#[cfg(windows)]
unsafe fn give(base: usize, item: u32) -> String {
    #[repr(C, align(16))]
    struct Block([u8; 0xA0]);
    unsafe {
        let ped = *((base + PLAYER_PED) as *const usize);
        if ped == 0 {
            return "NO PLAYER YET".to_owned();
        }
        let handle = *((ped + ENTITY_HANDLE) as *const u32);
        let component = std::mem::transmute::<usize, unsafe extern "system" fn(u32) -> usize>(base + INVENTORY_OF)(handle);
        if component == 0 {
            return "NO INVENTORY COMPONENT".to_owned();
        }
        let id_ok = |component: usize| {
            std::mem::transmute::<usize, unsafe extern "system" fn(usize) -> u8>(base + INVENTORY_ID_OK)(component) != 0
        };
        // The id as the check reads it (the component's second virtual),
        // and where we take it to be kept: they must agree before it is touched.
        let vtable = *(component as *const usize);
        let read_id = std::mem::transmute::<usize, unsafe extern "system" fn(usize) -> u32>(*((vtable + 8) as *const usize));
        let was_ok = id_ok(component);
        let seen = read_id(component);
        // Where the component keeps that id: the one place in it that holds it.
        let places: Vec<usize> = (0..0x200).step_by(4).map(|at| component + at).filter(|&at| *(at as *const u32) == seen).collect();
        let spoof = !was_ok && places.len() == 1;
        if !was_ok && !spoof {
            return "INVENTORY ID NOT FOUND".to_owned();
        }
        let at = places.first().copied().unwrap_or(0);
        let kept = seen;
        let mut blocks = [Block([0; 0xA0]), Block([0; 0xA0]), Block([0; 0xA0])];
        if spoof {
            *PUT_BACK.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = (at, kept);
            let slots = blocks[0].0.as_mut_ptr().add(0x50) as *mut usize;
            *slots = nothing as *const () as usize;
            *slots.add(1) = put_id_back as *const () as usize;
            *slots.add(2) = nothing as *const () as usize;
            *(at as *mut u32) = OFFLINE_ID;
            if read_id(component) != OFFLINE_ID || !id_ok(component) {
                *(at as *mut u32) = kept;
                *PUT_BACK.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = (0, 0);
                return "OFFLINE ID NOT ACCEPTED".to_owned();
            }
        }
        let mut out = 0u32;
        with_script_lock(base, || {
            std::mem::transmute::<
                usize,
                unsafe extern "system" fn(*mut u32, usize, u32, u32, u8, u8, *mut Block, *mut Block, *mut Block),
            >(base + GIVE)(
                &mut out,
                ped,
                item,
                0,
                0,
                0,
                &mut blocks[0],
                &mut blocks[1],
                &mut blocks[2],
            )
        });
        if spoof {
            *(at as *mut u32) = kept;
            *PUT_BACK.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = (0, 0);
        }
        let failed = *((base + GIVE_FAILED) as *const u32);
        if out == failed || out == 0 { format!("NOT GIVEN {out:08X}") } else { format!("GIVEN {out:08X}") }
    }
}

/// The one-at-a-time hash of the lower-case name (weather types go by it).
fn joaat(name: &str) -> u32 {
    let mut hash = 0u32;
    for byte in name.bytes() {
        hash = hash.wrapping_add(u32::from(byte.to_ascii_lowercase()));
        hash = hash.wrapping_add(hash << 10);
        hash ^= hash >> 6;
    }
    hash = hash.wrapping_add(hash << 3);
    hash ^= hash >> 11;
    hash.wrapping_add(hash << 15)
}

/// `VICTORY_BENCH_SETUP`: the same scene every run, with nobody at the keys.
/// Parts separated by `;`, each optional, in any order:
///
/// - `x,y,z` or `x,y,z,heading`: where the player's ped is put (world
///   metres; heading in degrees, 0 north / +y, counter-clockwise). Without
///   it the ped stays where the save has it.
/// - `hour=H`, `minute=M`: the clock.
/// - `weather=<name>`: a weather type by name (`sunny`, `clear`,
///   `extrasunny`, `clouds`, `overcast`, `rain`, `thunder`, `foggy`, ...).
/// - `freeze=1`: the clock is put back every half second, the ped back when
///   it is more than `hold` metres off (default 3), the weather set again
///   every `weather_every` seconds (default 0: once).
/// - `wanted=0`: the wanted level cleared and its maximum set to 0.
/// - `delay=S`: seconds the ped must have been there, standing still,
///   before any of it (default 8).
///
/// Example: `-2354.0,-5526.0,3.5,90;hour=13;minute=0;weather=extrasunny;freeze=1;wanted=0`.
/// Logs `spawn: bench ready` with the ped's place first (so a run with only
/// `hour=13` tells the coordinates of the spot), and `spawn: bench applied`.
#[derive(Debug, PartialEq, Clone, Default)]
struct Bench {
    at: Option<[f32; 3]>,
    heading: Option<f32>,
    hour: Option<i32>,
    minute: i32,
    weather: Option<String>,
    weather_every: f32,
    freeze: bool,
    hold: f32,
    wanted: Option<u64>,
    delay: f32,
}

#[derive(Default)]
struct BenchState {
    /// The ped, where and since when it has stood there.
    seen: Option<(usize, [f32; 3], Instant)>,
    applied: Option<Instant>,
    clock: Option<Instant>,
    weather: Option<Instant>,
    moved_back: u32,
}

impl Bench {
    fn parse(text: &str) -> Option<Bench> {
        let mut bench = Bench { hold: 3.0, delay: 8.0, ..Bench::default() };
        for part in text.split(';').map(str::trim).filter(|p| !p.is_empty()) {
            match part.split_once('=') {
                Some((key, value)) => {
                    let value = value.trim();
                    match key.trim() {
                        "hour" => bench.hour = Some(value.parse::<i32>().ok().filter(|h| (0..24).contains(h))?),
                        "minute" => bench.minute = value.parse::<i32>().ok().filter(|m| (0..60).contains(m))?,
                        "weather" => bench.weather = Some(value.to_owned()).filter(|w| !w.is_empty()),
                        "weather_every" => bench.weather_every = value.parse().ok().filter(|s: &f32| *s >= 0.0)?,
                        "freeze" => bench.freeze = value == "1",
                        "hold" => bench.hold = value.parse().ok().filter(|m: &f32| *m > 0.0)?,
                        "wanted" => bench.wanted = Some(value.parse::<u64>().ok().filter(|w| *w <= 6)?),
                        "delay" => bench.delay = value.parse().ok().filter(|s: &f32| *s >= 0.0)?,
                        _ => return None,
                    }
                }
                None => {
                    let numbers: Vec<f32> = part.split(',').map(|n| n.trim().parse::<f32>().ok().filter(|v| v.is_finite())).collect::<Option<_>>()?;
                    match numbers[..] {
                        [x, y, z] => bench.at = Some([x, y, z]),
                        [x, y, z, heading] => (bench.at, bench.heading) = (Some([x, y, z]), Some(heading)),
                        _ => return None,
                    }
                }
            }
        }
        Some(bench)
    }

    /// One look: waits for the ped to stand in the world, sets the scene
    /// once, then keeps what `freeze` asks kept.
    ///
    /// # Safety
    /// `base` is the checked title image, and this is one of its threads.
    #[cfg(windows)]
    unsafe fn step(&self, base: usize, state: &mut BenchState) {
        unsafe {
            let ped = *((base + PLAYER_PED) as *const usize);
            if ped == 0 {
                state.seen = None;
                return;
            }
            let here = position(ped);
            let Some(applied) = state.applied else {
                // In the world: the same ped, somewhere, not moved for `delay` seconds.
                let still = state.seen.filter(|&(p, at, _)| p == ped && distance(at, here) < 0.25 && here != [0.0; 3]);
                let Some((_, _, since)) = still else {
                    state.seen = Some((ped, here, Instant::now()));
                    return;
                };
                if since.elapsed().as_secs_f32() < self.delay {
                    return;
                }
                tracing::info!(x = here[0], y = here[1], z = here[2], heading = heading_of(ped), "spawn: bench ready, the ped is at");
                if let Some(at) = self.at {
                    put(base, ped, at, self.heading);
                }
                self.clock(base);
                self.weather(base);
                if let Some(level) = self.wanted {
                    let mut player = [0u64; 2];
                    std::mem::transmute::<usize, unsafe extern "system" fn(*mut u64)>(base + PLAYER_REF)(player.as_mut_ptr());
                    if player[0] != 0 {
                        let native = |rva: usize, args: &mut [u64]| {
                            let mut result = [0u64; 4];
                            let mut call = NativeCall { args: args.as_mut_ptr(), result: result.as_mut_ptr(), count: args.len() as i32 };
                            std::mem::transmute::<usize, Native>(base + rva)(&mut call);
                        };
                        native(SET_MAX_WANTED_LEVEL, &mut [level]);
                        native(SET_PLAYER_WANTED_LEVEL, &mut [player[0], player[1], level]);
                    }
                }
                let now = position(ped);
                tracing::info!(
                    x = now[0],
                    y = now[1],
                    z = now[2],
                    heading = heading_of(ped),
                    hour = *((base + CLOCK_HOUR) as *const i32),
                    minute = *((base + CLOCK_MINUTE) as *const i32),
                    weather = self.weather.as_deref().unwrap_or("-"),
                    freeze = self.freeze,
                    "spawn: bench applied"
                );
                (state.applied, state.clock, state.weather) = (Some(Instant::now()), Some(Instant::now()), Some(Instant::now()));
                return;
            };
            if !self.freeze {
                return;
            }
            if state.clock.is_none_or(|at| at.elapsed() > Duration::from_millis(500)) {
                state.clock = Some(Instant::now());
                self.clock(base);
            }
            if self.weather_every > 0.0 && state.weather.is_none_or(|at| at.elapsed().as_secs_f32() > self.weather_every) {
                state.weather = Some(Instant::now());
                self.weather(base);
            }
            if let Some(at) = self.at.filter(|&at| distance(at, here) > self.hold) {
                put(base, ped, at, self.heading);
                state.moved_back += 1;
                // (Not a line a frame when the ground under the spot is not there.)
                if state.moved_back.is_power_of_two() {
                    tracing::info!(
                        times = state.moved_back,
                        after_s = applied.elapsed().as_secs(),
                        x = here[0],
                        y = here[1],
                        z = here[2],
                        "spawn: bench put the ped back, it was at"
                    );
                }
            }
        }
    }

    #[cfg(windows)]
    unsafe fn clock(&self, base: usize) {
        if let Some(hour) = self.hour {
            // SAFETY: the caller's.
            unsafe { std::mem::transmute::<usize, unsafe extern "system" fn(i32, i32, i32)>(base + CLOCK_PUT)(hour, self.minute, 0) };
        }
    }

    #[cfg(windows)]
    unsafe fn weather(&self, base: usize) {
        let Some(name) = &self.weather else { return };
        // SAFETY: the caller's.
        unsafe {
            let index = std::mem::transmute::<usize, unsafe extern "system" fn(u32) -> u32>(base + WEATHER_INDEX)(joaat(name));
            if index >= *((base + WEATHER_COUNT) as *const u32) {
                tracing::warn!(name, "spawn: bench weather name not known to the title");
                return;
            }
            with_script_lock(base, || {
                std::mem::transmute::<usize, unsafe extern "system" fn(u32, u32)>(base + WEATHER_NOW)(index, 0);
                for timer in WEATHER_TIMERS {
                    *((base + timer) as *mut u32) = 0;
                }
            });
        }
    }
}

fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

/// The rows of an upright entity facing `heading` degrees (0: +y, counter-clockwise): right, forward.
fn facing(heading: f32) -> ([f32; 3], [f32; 3]) {
    let (sin, cos) = heading.to_radians().sin_cos();
    ([cos, sin, 0.0], [-sin, cos, 0.0])
}

/// An entity's heading in degrees, 0 to 360, from its forward row.
unsafe fn heading_of(entity: usize) -> f32 {
    let forward = unsafe { *((entity + 0x50) as *const [f32; 3]) };
    (-forward[0]).atan2(forward[1]).to_degrees().rem_euclid(360.0)
}

/// Puts an entity at a world position, upright and facing `heading` if given.
///
/// # Safety
/// `base` is the checked title image, `entity` one of its entities, and
/// this is one of its threads.
#[cfg(windows)]
unsafe fn put(base: usize, entity: usize, to: [f32; 3], heading: Option<f32>) {
    #[repr(C, align(16))]
    struct Matrix([f32; 16]);
    unsafe {
        let vtable = *(entity as *const usize);
        let set = *((vtable + VT_SET_MATRIX) as *const usize);
        let mut matrix = Matrix(*((entity + 0x40) as *const [f32; 16]));
        if let Some(heading) = heading {
            let (right, forward) = facing(heading);
            matrix.0[0..3].copy_from_slice(&right);
            matrix.0[4..7].copy_from_slice(&forward);
            matrix.0[8..11].copy_from_slice(&[0.0, 0.0, 1.0]);
        }
        let (local, sector) = to_sectors(to);
        matrix.0[12..15].copy_from_slice(&local);
        matrix.0[15] = f32::from_ne_bytes(std::mem::transmute::<[i16; 2], [u8; 4]>(sector));
        with_script_lock(base, || {
            std::mem::transmute::<usize, unsafe extern "system" fn(usize, *const Matrix, u8, u8, u8)>(set)(entity, &matrix, 1, 1, 0)
        });
    }
}

/// The script hook's state.
struct Script {
    tried: std::sync::atomic::AtomicBool,
    hooked: std::sync::atomic::AtomicBool,
    base: std::sync::atomic::AtomicUsize,
    /// The patched handler's own first instructions and a jump back into it.
    original: std::sync::atomic::AtomicUsize,
    /// A clone asked for and not there yet.
    awaited: Mutex<Option<Awaited>>,
    said: Mutex<Option<String>>,
}

/// The clone native only asks for the ped (it answers with the request,
/// not a ped): the ped turns up in the pool some frames later.
struct Awaited {
    /// The peds there were when it was asked for.
    before: Vec<usize>,
    model: u64,
    /// Where the ped it copies stood.
    at: [f32; 3],
    /// Where the player stood.
    player_at: [f32; 3],
    since: Instant,
    looked: Instant,
    /// Wherever it turns up (a character made, not a copy of a ped standing there).
    anywhere: bool,
    /// The ped found and when: a made protagonist is let settle before the
    /// player becomes it (run 33: becoming one 0.2 s old, the title
    /// crashed 2 s later on a ped not there).
    found: Option<(usize, Instant)>,
}

/// The protagonist the title's next ped-making call makes instead of its own.
static WANTED: Mutex<Option<u64>> = Mutex::new(None);

/// The two protagonists' models (the title's script makes a spare of the one not played).
const PROTAGONISTS: [u64; 2] = [0xFBF1_DAE4_1545_B75D, 0x6B13_B6B4_3F95_9856];
/// Their looks as the title's own ped-making call gave them (slots 8 and 9),
/// the values the switch was tested with in game.
const PROTAGONIST_LOOKS: [(u64, u32); 2] = [(0x1120_41BD_2ECA_5F61, 0xFF0F_0403), (0x7A25_1297_3D00_FBCE, 0xFF0F_0403)];

static SCRIPT: Script = Script {
    tried: std::sync::atomic::AtomicBool::new(false),
    hooked: std::sync::atomic::AtomicBool::new(false),
    base: std::sync::atomic::AtomicUsize::new(0),
    original: std::sync::atomic::AtomicUsize::new(0),
    awaited: Mutex::new(None),
    said: Mutex::new(None),
};

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn VirtualAlloc(at: *mut c_void, size: usize, kind: u32, protect: u32) -> *mut c_void;
    fn VirtualProtect(at: *mut c_void, size: usize, protect: u32, old: *mut u32) -> i32;
    fn FlushInstructionCache(process: isize, at: *const c_void, size: usize) -> i32;
}

/// Makes the title's `SCRIPT_HOOK` handler come through [`in_script`].
/// Off with `VICTORY_SPAWN_SCRIPT=0`. `false`: left as it was.
///
/// # Safety
/// `base` is the checked title image.
#[cfg(windows)]
unsafe fn hook_scripts(base: usize) -> bool {
    if std::env::var_os("VICTORY_SPAWN_SCRIPT").is_some_and(|v| v == "0") {
        return false;
    }
    unsafe {
        let Some(moved) = patch(base + SCRIPT_HOOK, &SCRIPT_HOOK_BYTES, in_script as *const () as usize) else { return false };
        SCRIPT.original.store(moved, Ordering::Relaxed);
        SCRIPT.base.store(base, Ordering::Relaxed);
        SCRIPT.hooked.store(true, Ordering::Relaxed);
        // Supply requested protagonists.
        for (i, (rva, bytes, hook)) in WATCHED.iter().enumerate() {
            if let Some(moved) = patch(base + rva, bytes, *hook as usize) {
                WATCH_ORIGINAL[i].store(moved, Ordering::Relaxed);
            }
        }
        true
    }
}

/// Makes the code at `at` (which must begin with `bytes`: whole
/// instructions, none relative, 12 or more) jump to `hook`. The moved
/// instructions and a jump back behind them: the address to call for the
/// code as it was.
///
/// # Safety
/// `at` is code of the checked title image.
#[cfg(windows)]
unsafe fn patch(at: usize, bytes: &[u8], hook: usize) -> Option<usize> {
    unsafe {
        let at = at as *mut u8;
        let n = bytes.len();
        if n < 12 || std::slice::from_raw_parts(at, n) != bytes {
            return None;
        }
        let moved = VirtualAlloc(std::ptr::null_mut(), 64, 0x3000, 0x40) as *mut u8;
        if moved.is_null() {
            return None;
        }
        std::ptr::copy_nonoverlapping(at, moved, n);
        std::ptr::copy_nonoverlapping([0xFFu8, 0x25, 0, 0, 0, 0].as_ptr(), moved.add(n), 6);
        (moved.add(n + 6) as *mut usize).write_unaligned(at as usize + n);
        // `mov rax, hook; jmp rax`, no-ops to the instructions' end.
        let mut code = vec![0x90u8; n];
        code[..2].copy_from_slice(&[0x48, 0xB8]);
        code[2..10].copy_from_slice(&hook.to_le_bytes());
        code[10..12].copy_from_slice(&[0xFF, 0xE0]);
        let mut old = 0u32;
        if VirtualProtect(at.cast(), n, 0x40, &mut old) == 0 {
            return None;
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), at, n);
        let mut ignored = 0u32;
        VirtualProtect(at.cast(), n, old, &mut ignored);
        FlushInstructionCache(-1, at.cast(), n);
        Some(moved as usize)
    }
}

/// The runtime hook: the protagonist creation variant (0x84FAC91ED5FE7B56)
/// consumes WANTED once loaded.
#[cfg(windows)]
static WATCHED: [(usize, &[u8], extern "system" fn(*mut NativeCall)); 1] = [
    (
        0x4BC_8CF0,
        &[0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0x88, 0x00, 0x00, 0x00, 0x83, 0x79, 0x10, 0x00, 0x48, 0x89, 0xCE],
        watch_protagonist,
    ),
];
static WATCH_ORIGINAL: [std::sync::atomic::AtomicUsize; 1] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; 1];

#[cfg(windows)]
extern "system" fn watch_protagonist(call: *mut NativeCall) {
    // SAFETY: the title's own call block, on its script thread.
    unsafe {
        if (*call).count >= 0 {
            // Wait for the requested model before changing the title's call.
            let wanted = WANTED.try_lock().ok().and_then(|mut wanted| {
                let model = (*wanted)?;
                if !PROTAGONISTS.contains(&model) {
                    return None;
                }
                let mut args = [model, 0, 0, 0];
                let mut result = [0u64; 4];
                let mut asked = NativeCall { args: args.as_mut_ptr(), result: result.as_mut_ptr(), count: 1 };
                let base = SCRIPT.base.load(Ordering::Relaxed);
                std::mem::transmute::<usize, Native>(base + HAS_MODEL_LOADED)(&mut asked);
                if result[0] as u8 != 0 {
                    wanted.take()
                } else {
                    *SCRIPT.said.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some("ITS MODEL IS NOT LOADED".to_owned());
                    None
                }
            });
            if let (Some(model), true) = (wanted, (*call).count >= 10) {
                let which = usize::from(model == PROTAGONISTS[1]);
                let (look, look2) = PROTAGONIST_LOOKS[which];
                let args = (*call).args;
                *args = model;
                *args.add(8) = look;
                *args.add(9) = u64::from(look2);
            }
        }
        std::mem::transmute::<usize, Native>(WATCH_ORIGINAL[0].load(Ordering::Relaxed))(call);
    }
}

/// The patched handler: a script called it. Our work first, then the
/// handler's own.
#[cfg(windows)]
extern "system" fn in_script(call: *mut NativeCall) {
    // SAFETY: the title's own call block; `original` is the handler's code.
    unsafe {
        // (Not the registration's call with a negative count.)
        if (*call).count >= 0 {
            let base = SCRIPT.base.load(Ordering::Relaxed);
            // A clone awaited: a look ten times a second, on a script's thread.
            if let Ok(mut awaited) = SCRIPT.awaited.try_lock() {
                if awaited.as_ref().is_some_and(|a| a.looked.elapsed() > Duration::from_millis(100)) {
                    let mut waiting = awaited.take().unwrap();
                    waiting.looked = Instant::now();
                    match clone_arrived(base, &mut waiting) {
                        Some(said) => {
                            *SCRIPT.said.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(said);
                        }
                        None => *awaited = Some(waiting),
                    }
                }
            }
        }
        std::mem::transmute::<usize, Native>(SCRIPT.original.load(Ordering::Relaxed))(call)
    }
}

/// The peds of the player's pool that are in use.
unsafe fn peds(base: usize) -> Vec<usize> {
    unsafe {
        let player = *((base + PLAYER_PED) as *const usize);
        if player == 0 {
            return Vec::new();
        }
        let kind = (*((player + ENTITY_HANDLE) as *const u32) >> 17 & 0x1F) as usize;
        let pool = *((base + POOLS + kind * 8) as *const usize);
        if pool == 0 {
            return Vec::new();
        }
        let entities = *(pool as *const usize);
        let size = *((pool + 8) as *const u32) as usize;
        let slots = *((pool + 0xC) as *const u32) as usize;
        let marks = *((pool + 0x28) as *const *const u32);
        let mask = *((pool + 0x30) as *const u32);
        if entities == 0 || marks.is_null() || slots > 1 << 16 {
            return Vec::new();
        }
        (0..slots).filter(|&slot| !*marks.add(slot) & mask == 0).map(|slot| entities + slot * size).collect()
    }
}

/// Looks for an awaited clone (a ped that was not there, of that model,
/// nearest where its original stood, within 5 m) and makes the player
/// it. `None`: not there yet.
///
/// # Safety
/// `base` is the checked title image, and a title script is calling a native on this thread.
#[cfg(windows)]
unsafe fn clone_arrived(base: usize, awaited: &mut Awaited) -> Option<String> {
    unsafe {
        let player = *((base + PLAYER_PED) as *const usize);
        let model_of = |ped: usize| {
            let model = *((ped + ENTITY_MODEL) as *const usize);
            if model == 0 { 0 } else { *((model + MODEL_HASH) as *const u64) }
        };
        let clone = peds(base)
            .into_iter()
            .filter(|&ped| ped != player && !awaited.before.contains(&ped) && model_of(ped) == awaited.model)
            .map(|ped| (ped, distance(position(ped), awaited.at)))
            .filter(|&(_, metres)| awaited.anywhere || metres < 5.0)
            .min_by(|a, b| a.1.total_cmp(&b.1));
        let Some((clone, _)) = clone else {
            if awaited.since.elapsed() <= Duration::from_secs(if awaited.anywhere { 240 } else { 15 }) {
                return None;
            }
            if awaited.anywhere {
                *WANTED.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            }
            return Some("NO COPY TURNED UP".to_owned());
        };
        if awaited.anywhere {
            match awaited.found {
                Some((ped, since)) if ped == clone => {
                    if since.elapsed() < Duration::from_secs(4) {
                        return None;
                    }
                }
                _ => {
                    awaited.found = Some((clone, Instant::now()));
                    return None;
                }
            }
        }
        if awaited.anywhere {
            *WANTED.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
        let info = std::mem::transmute::<usize, unsafe extern "system" fn() -> usize>(base + PLAYER_INFO)();
        if info == 0 {
            return Some("COPY MADE. NO PLAYER INFO".to_owned());
        }
        let became =
            std::mem::transmute::<usize, unsafe extern "system" fn(usize, usize, u8, u8, u8) -> u8>(base + PLAYER_BECOMES)(info, clone, 0, 0, 0);
        if became == 0 {
            return Some("COPY MADE. NOT BECOME IT".to_owned());
        }
        // Where the player was, a step aside of the body left there.
        let here = awaited.player_at;
        put(base, clone, [here[0] + 1.0, here[1], here[2] + 0.5], None);
        Some("BECAME THE COPY".to_owned())
    }
}

/// An entity's place in the world.
unsafe fn position(entity: usize) -> [f32; 3] {
    unsafe {
        let local = *((entity + 0x70) as *const [f32; 3]);
        let sectors = *((entity + 0x7C) as *const [i16; 2]);
        [local[0] + SECTOR * f32::from(sectors[0]), local[1] + SECTOR * f32::from(sectors[1]), local[2]]
    }
}

/// An entity's population flags: bits 19 to 21 its kind, 3 for one a
/// script owns (story characters, a mission's peds). The title's own
/// IS_ENTITY_A_MISSION_ENTITY (handler RVA 0x3C0D820, test at 0x20843F0)
/// reads exactly this.
const POP_FLAGS: usize = 0xE8;
const POP_MASK: u32 = 0x38_0000;
const POP_SCRIPT: u32 = 0x18_0000;
/// Kind 2: becoming one crashed the title 3 s later in its handle look-up
/// (+0x50B420D, run 42, a ped 11 m away). What the kind is, is not known yet.
const POP_KIND_2: u32 = 0x10_0000;

/// A ped never taken: one a script owns (a story ped), one of kind 2, or a
/// protagonist. Taking one over or
/// copying it crashed the title (runs 24 and 41).
///
/// # Safety
/// `entity` is a live entity of the title's pools.
unsafe fn is_story(entity: usize, model: u64) -> bool {
    // SAFETY: as the caller promises.
    let flags = unsafe { *((entity + POP_FLAGS) as *const u32) };
    matches!(flags & POP_MASK, POP_SCRIPT | POP_KIND_2) || PROTAGONISTS.contains(&model)
}

/// The ped nearest the player's that is not a story ped: the ped, its
/// model's hash, how far it is; else what to tell the user.
///
/// # Safety
/// `base` is the checked title image, and this is one of its threads.
unsafe fn nearest(base: usize) -> Result<(usize, u64, f32), &'static str> {
    const NONE: &str = "NO OTHER PED FOUND";
    unsafe {
        let player = *((base + PLAYER_PED) as *const usize);
        if player == 0 {
            return Err(NONE);
        }
        // The player's own pool is the peds'.
        let kind = (*((player + ENTITY_HANDLE) as *const u32) >> 17 & 0x1F) as usize;
        let pool = *((base + POOLS + kind * 8) as *const usize);
        if pool == 0 {
            return Err(NONE);
        }
        let entities = *(pool as *const usize);
        let size = *((pool + 8) as *const u32) as usize;
        let slots = *((pool + 0xC) as *const u32) as usize;
        let marks = *((pool + 0x28) as *const *const u32);
        let mask = *((pool + 0x30) as *const u32);
        if entities == 0 || marks.is_null() || size <= POP_FLAGS + 4 || slots > 1 << 16 {
            return Err(NONE);
        }
        let here = position(player);
        let mut best: Option<(usize, u64, f32)> = None;
        let mut story = false;
        for slot in 0..slots {
            let entity = entities + slot * size;
            if !*marks.add(slot) & mask != 0 || entity == player {
                continue;
            }
            let model = *((entity + ENTITY_MODEL) as *const usize);
            if model == 0 {
                continue;
            }
            let hash = *((model + MODEL_HASH) as *const u64);
            if is_story(entity, hash) {
                story = true;
                continue;
            }
            let at = position(entity);
            let metres = ((at[0] - here[0]).powi(2) + (at[1] - here[1]).powi(2) + (at[2] - here[2]).powi(2)).sqrt();
            if best.is_none_or(|(_, _, least)| metres < least) {
                best = Some((entity, hash, metres));
            }
        }
        match best {
            Some((entity, hash, metres)) => {
                let pop = (*((entity + POP_FLAGS) as *const u32) >> 19) & 7;
                tracing::info!(model = format_args!("{hash:016x}"), metres, pop, "spawn: nearest ped taken");
                Ok((entity, hash, metres))
            }
            None if story => Err("NO SAFE PED NEARBY"),
            None => Err(NONE),
        }
    }
}

/// Where a teleport goes.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Goal {
    Forward,
    Up,
    Save,
    Saved,
    Spot([f32; 3]),
}

/// A world position as an entity's matrix keeps it: x and y within their
/// sector, z, the sectors' numbers.
fn to_sectors([x, y, z]: [f32; 3]) -> ([f32; 3], [i16; 2]) {
    let (sx, sy) = ((x / SECTOR) as i16, (y / SECTOR) as i16);
    ([x - SECTOR * f32::from(sx), y - SECTOR * f32::from(sy), z], [sx, sy])
}

/// Moves the player's ped to `goal` (on foot: a vehicle
/// the ped sits in is not moved). Says what happened.
///
/// # Safety
/// `base` is the checked title image, and this is one of its threads.
#[cfg(windows)]
unsafe fn teleport(base: usize, goal: Goal, saved: &mut Option<[f32; 3]>) -> String {
    #[repr(C, align(16))]
    struct Matrix([f32; 16]);
    unsafe {
        let ped = *((base + PLAYER_PED) as *const usize);
        if ped == 0 {
            return "NO PLAYER YET".to_owned();
        }
        let vtable = *(ped as *const usize);
        let set = *((vtable + VT_SET_MATRIX) as *const usize);
        // The image's size, as `title_base` read it.
        let pe = base + (*((base + 0x3c) as *const u32)) as usize;
        let image = base..base + *((pe + 0x50) as *const u32) as usize;
        if !image.contains(&vtable) || !image.contains(&set) {
            return "PLAYER NOT AS EXPECTED".to_owned();
        }
        let mut matrix = Matrix(*((ped + 0x40) as *const [f32; 16]));
        let sectors = *((ped + 0x7C) as *const [i16; 2]);
        let at = [
            matrix.0[12] + SECTOR * f32::from(sectors[0]),
            matrix.0[13] + SECTOR * f32::from(sectors[1]),
            matrix.0[14],
        ];
        let forward = [matrix.0[4], matrix.0[5], matrix.0[6]];
        let to = match goal {
            Goal::Forward => [at[0] + 25.0 * forward[0], at[1] + 25.0 * forward[1], at[2] + 1.0],
            Goal::Up => [at[0], at[1], at[2] + 25.0],
            Goal::Save => {
                *saved = Some(at);
                return format!("SAVED {:.0} {:.0} {:.0}", at[0], at[1], at[2]);
            }
            Goal::Saved => match *saved {
                Some(spot) => [spot[0], spot[1], spot[2] + 1.0],
                None => return "NO SPOT SAVED".to_owned(),
            },
            Goal::Spot(spot) => [spot[0], spot[1], spot[2] + 1.0],
        };
        let (local, sector) = to_sectors(to);
        matrix.0[12..15].copy_from_slice(&local);
        matrix.0[15] = f32::from_ne_bytes(std::mem::transmute::<[i16; 2], [u8; 4]>(sector));
        let lock = base + SCRIPT_LOCK;
        std::mem::transmute::<usize, unsafe extern "system" fn(usize)>(base + LOCK)(lock);
        std::mem::transmute::<usize, unsafe extern "system" fn(usize, *const Matrix, u8, u8, u8)>(set)(ped, &matrix, 1, 1, 0);
        std::mem::transmute::<usize, unsafe extern "system" fn(usize)>(base + UNLOCK)(lock);
        format!("FROM {:.0} {:.0} {:.0} TO {:.0} {:.0} {:.0}", at[0], at[1], at[2], to[0], to[1], to[2])
    }
}

#[cfg(not(windows))]
pub fn tick() {}

#[cfg(test)]
mod tests {
    use super::*;

    fn lists() -> (Vec<String>, Vec<Place>) {
        let models = (0..254).map(|i| format!("model_{i}")).collect();
        let places = ["A|One|1|2|3", "A|Two|4|5|6", "B|A very long place name that does not fit the box at all|7|8|9.5", "C|Last|0|0|0"]
            .iter()
            .filter_map(|l| parse_place(l))
            .collect();
        (models, places)
    }

    #[test]
    fn menus_fit_the_box_and_lead_where_they_say() {
        let (models, places) = lists();
        let categories = categories(&places);
        assert_eq!(categories, [("A".to_owned(), 0, 2), ("B".to_owned(), 2, 1), ("C".to_owned(), 3, 1)]);
        let items = vec![(7, "weapon_melee_bat".to_owned())];
        let lists = Lists { models: &models, items: &items, places: &places, categories: &categories };
        for screen in [Screen::Main, Screen::Player, Screen::Vehicles, Screen::Characters, Screen::Items, Screen::Teleport, Screen::Categories, Screen::Places(1), Screen::World, Screen::Credits] {
            let items = count(screen, &lists);
            assert!(items > 0);
            for cursor in [0, items - 1] {
                let (lines, chosen) = rendered(screen, cursor, &lists, "A NOTE THAT IS MUCH LONGER THAN THE BOX IS WIDE");
                assert_eq!(lines.len(), LINES);
                assert!(lines.iter().all(|l| l.chars().count() <= COLUMNS), "{screen:?}");
                assert!((2..2 + ROWS).contains(&chosen));
                assert!(lines[chosen].contains(&item(screen, cursor, &lists).0.chars().take(20).collect::<String>()));
            }
        }
        // The first menu's items open menus and say so; the lists do things.
        let (lines, chosen) = rendered(Screen::Main, 0, &lists, "");
        assert!(lines[2].starts_with("PLAYER") && lines[2].ends_with('>') && lines[2].len() == COLUMNS);
        assert_eq!(chosen, 2);
        assert_eq!(item(Screen::Main, 5, &lists).1, Choice::Open(Screen::Categories));
        assert_eq!((lines[0].as_str(), lines[1].as_str()), ("MANDYMENU", "XBOX MENU"));
        assert_eq!(lines[LINES - 2], format!("DEL SELECT  INS BACK{:>12}", "1/8"));
        assert_eq!(lines[LINES - 1], "DEVELOPED BY TSUREMEN");
        assert_eq!(MAIN.map(|(name, _)| name), ["PLAYER", "CHARACTERS", "VEHICLES", "ITEMS", "TELEPORT", "PLACES", "WORLD", "CREDITS"]);
        assert_eq!(item(Screen::Credits, 1, &lists), ("DEVELOPED BY TSUREMEN".to_owned(), Choice::Nothing));
        assert_eq!(rendered(Screen::Credits, 0, &lists, "").0[1], "CREDITS");
        assert_eq!(PLAYER.map(|(name, _)| name), ["HEAL AND REPAIR", "GOD MODE ON", "GOD MODE OFF", "WANTED LEVEL UP", "WANTED LEVEL DOWN", "CLEAR WANTED LEVEL", "BECOME NEAREST PED"]);
        assert_eq!(item(Screen::Player, 5, &lists).1, Choice::Wanted(0));
        assert_eq!(count(Screen::Characters, &lists), 2);
        assert_eq!(title(Screen::Characters, &lists), "CHARACTERS");
        assert_eq!(item(Screen::Characters, 0, &lists), ("JASON".to_owned(), Choice::BecomeProtagonist(0xFBF1_DAE4_1545_B75D)));
        assert_eq!(item(Screen::Characters, 1, &lists), ("LUCIA".to_owned(), Choice::BecomeProtagonist(0x6B13_B6B4_3F95_9856)));
        assert_eq!(item(Screen::Characters, 2, &lists).1, Choice::Nothing);
        assert_eq!(item(Screen::Items, 0, &lists), ("WEAPON_MELEE_BAT".to_owned(), Choice::Give(0)));
        assert_eq!(item(Screen::Categories, 1, &lists), ("B 1".to_owned(), Choice::Open(Screen::Places(1))));
        assert_eq!(item(Screen::Places(1), 0, &lists).1, Choice::Go(Goal::Spot([7.0, 8.0, 9.5])));
        assert_eq!(item(Screen::Places(0), 2, &lists).1, Choice::Nothing);
        assert_eq!(item(Screen::Vehicles, 253, &lists), ("MODEL_253".to_owned(), Choice::Spawn(253)));
        // A second page of a long list.
        let (lines, chosen) = rendered(Screen::Vehicles, ROWS + 2, &lists, "");
        assert_eq!((lines[2].clone(), chosen), (format!("MODEL_{ROWS}"), 4));
        assert!(lines[LINES - 2].ends_with(&format!(" {}/254", ROWS + 3)));
        assert!(parse_place("A|No numbers").is_none() && parse_place("A|B|1|x|3").is_none());
    }

    #[test]
    fn a_bench_setup_is_read() {
        let bench = Bench::parse("-2354.5, -5526, 3.5, 90; hour=13;minute=30;weather=extrasunny;freeze=1;wanted=0").unwrap();
        assert_eq!(bench.at, Some([-2354.5, -5526.0, 3.5]));
        assert_eq!((bench.heading, bench.hour, bench.minute), (Some(90.0), Some(13), 30));
        assert_eq!((bench.weather.as_deref(), bench.freeze, bench.wanted), (Some("extrasunny"), true, Some(0)));
        assert_eq!((bench.hold, bench.delay, bench.weather_every), (3.0, 8.0, 0.0));
        // Only a clock: the ped stays, nothing is kept.
        let clock = Bench::parse("hour=9").unwrap();
        assert_eq!((clock.at, clock.hour, clock.freeze), (None, Some(9), false));
        assert_eq!(Bench::parse("1,2,3").unwrap().heading, None);
        for bad in ["hour=24", "1,2", "1,2,x", "speed=3", "minute=-1", "wanted=7"] {
            assert_eq!(Bench::parse(bad), None, "{bad}");
        }
        // The hash of weather names, as GTA V's `adder` has it.
        assert_eq!(joaat("ADDER"), 0xB779_A091);
        // North, then a quarter turn to the left: facing -x.
        let close = |a: [f32; 3], b: [f32; 3]| distance(a, b) < 1e-6;
        assert!(close(facing(0.0).1, [0.0, 1.0, 0.0]) && close(facing(0.0).0, [1.0, 0.0, 0.0]));
        assert!(close(facing(90.0).1, [-1.0, 0.0, 0.0]) && close(facing(90.0).0, [0.0, 1.0, 0.0]));
    }

    #[test]
    fn positions_split_into_sectors_as_the_title_does() {
        // Truncated toward zero, like the title's own placement (vroundps 3).
        assert_eq!(to_sectors([100.0, -70.0, 5.0]), ([4.0, -6.0, 5.0], [3, -2]));
        assert_eq!(to_sectors([10.0, 31.5, -2.0]), ([10.0, 31.5, -2.0], [0, 0]));
    }

    #[test]
    fn model_hashes_match_the_title() {
        // The title's own cheat handlers load these two constants.
        assert_eq!(model_hash("jetmax"), 0x71C4_65A1_4056_5342);
        assert_eq!(model_hash("Annihilator"), 0x1D27_91CE_E56C_976B);
    }
}
