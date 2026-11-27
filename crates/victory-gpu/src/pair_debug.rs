//! `VICTORY_WAVE_PAIRS_DEBUG=1`: what paired wave64 programs' meetings counted
//! (`victory_shader::emit::pairs_debug`), per program, logged once a second.
//!
//! A program translated with the switch writes its counters through the root
//! view `u<SLOT_PAIR_DEBUG>`; every program gets a place of its own in one
//! CPU-visible buffer, which the frame line reads as the GPU left it (a count
//! written while it is read shows the next second).

use std::collections::HashMap;
use std::sync::Mutex;

use victory_shader::emit::PAIR_DEBUG_DWORDS;
use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::host::host;

/// Programs with a place; later ones share the last.
const PLACES: u32 = 4096;
/// Bytes between two programs' places.
const STRIDE: u64 = 256;

struct Debug {
    _buffer: ID3D12Resource,
    data: *mut u32,
    gpu: u64,
    /// Program hash: its place.
    places: HashMap<String, u32>,
    /// Per place: the counts (dwords 0-2) last logged.
    logged: Vec<[u32; 3]>,
}

// SAFETY: the mapping is of the buffer the struct owns; all access is under the mutex.
unsafe impl Send for Debug {}

/// `None`: not made yet; `Some(None)`: could not be made.
static DEBUG: Mutex<Option<Option<Debug>>> = Mutex::new(None);

fn make() -> Option<Debug> {
    let bytes = u64::from(PLACES) * STRIDE;
    let (buffer, data) = host()?.shared_buffer(bytes)?;
    crate::host::name(&buffer, || "paired wave debug counters".to_owned());
    // SAFETY: a fresh mapping of that many bytes.
    unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    tracing::info!("paired wave debug counters: on (VICTORY_WAVE_PAIRS_DEBUG=1)");
    Some(Debug { _buffer: buffer, data: data.cast(), gpu, places: HashMap::new(), logged: Vec::new() })
}

/// The address a dispatch of the program `hash` binds at `u<SLOT_PAIR_DEBUG>`.
pub(crate) fn address(hash: &str) -> Option<u64> {
    let mut debug = DEBUG.lock().unwrap_or_else(|e| e.into_inner());
    let d = debug.get_or_insert_with(make).as_mut()?;
    let next = (d.places.len() as u32).min(PLACES - 1);
    let place = *d.places.entry(hash.to_owned()).or_insert(next);
    if d.logged.len() <= place as usize {
        d.logged.resize(place as usize + 1, [0; 3]);
    }
    Some(d.gpu + u64::from(place) * STRIDE)
}

/// With the per-second frame line: each program whose counts grew since the last line.
pub(crate) fn line() {
    let mut debug = DEBUG.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(d)) = debug.as_mut() else {
        return;
    };
    let mut rows: Vec<(&String, [u32; PAIR_DEBUG_DWORDS as usize])> = Vec::new();
    for (hash, &place) in &d.places {
        let mut c = [0u32; PAIR_DEBUG_DWORDS as usize];
        for (k, c) in c.iter_mut().enumerate() {
            // SAFETY: inside the mapping (place < PLACES, k < STRIDE / 4); the GPU may be
            // writing it.
            *c = unsafe { d.data.add(place as usize * (STRIDE / 4) as usize + k).read_volatile() };
        }
        let was = &mut d.logged[place as usize];
        if c[..3] != was[..] {
            rows.push((hash, c));
            was.copy_from_slice(&c[..3]);
        }
    }
    rows.sort_unstable_by(|a, b| b.1[0].cmp(&a.1[0]).then_with(|| a.0.cmp(b.0)));
    for (hash, c) in rows {
        tracing::warn!(
            "paired waves #{hash} (totals): {} waits timed out, {} meetings skipped by a dead pair, {} arrivals at a dead partner; last timeout at meeting {} (partner's last published: {}, counts {} vs {}; meeting numbers are VICTORY_WAVE_PAIRS_WHY's, -1 = none)",
            c[0],
            c[1],
            c[2],
            c[3].wrapping_sub(1) as i32,
            c[4].wrapping_sub(1) as i32,
            c[5],
            c[6],
        );
    }
}
