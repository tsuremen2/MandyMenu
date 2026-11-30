//! Checks that need no game: the XInput stand-in, finding and hooking a
//! made-up game image, and the box's picture.

use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};

#[test]
fn xinput_calls_reach_the_system_dll() {
    let mut state = [0u8; 16];
    let r = crate::xinput::XInputGetState(0, state.as_mut_ptr().cast());
    // 0: a pad in slot 0; 1167: none. Anything else: not the system's answer.
    assert!(r == 0 || r == 1167, "XInputGetState gave {r}");
    assert_eq!(crate::xinput::XInputGetState(9, state.as_mut_ptr().cast()), 160, "a bad slot is ERROR_BAD_ARGUMENTS");
}

static READS: AtomicU32 = AtomicU32::new(0);

extern "system" fn fake_reading(_this: usize, kind: u32, _device: usize, out: usize) -> i32 {
    READS.fetch_add(1, Ordering::Relaxed);
    (kind + out as u32) as i32
}
static mut FAKE_VTABLE: [usize; 8] = [0; 8];
static mut FAKE_OBJECT: [usize; 2] = [0, 0];

extern "system" fn fake_create(out: *mut usize) -> i32 {
    // SAFETY: test-only statics, set up before.
    unsafe {
        FAKE_OBJECT[0] = &raw mut FAKE_VTABLE as usize;
        *out = &raw const FAKE_OBJECT as usize;
    }
    0
}

/// Commits `[at, at + size)` of a reservation.
unsafe fn commit(at: usize, size: usize) {
    // SAFETY: inside the reservation made by the test.
    let p = unsafe { VirtualAlloc(at as *const _, size, MEM_COMMIT, PAGE_READWRITE) };
    assert!(!p.is_null());
}

#[test]
fn a_game_image_is_found_and_its_input_reads_come_through_the_menu() {
    const CHEAT_TABLE: usize = 0x63B_6D10;
    const SIZE: usize = 0x700_0000;
    // SAFETY: a test image of our own, written before it is looked for.
    unsafe {
        let base = VirtualAlloc(std::ptr::null(), SIZE, MEM_RESERVE, PAGE_READWRITE) as usize;
        assert_ne!(base, 0);
        commit(base, 0x1000);
        commit(base + (CHEAT_TABLE & !0xFFF), 0x2000);
        commit(base + 0x10_0000, 0x1000);
        // Headers: MZ, PE at 0x80, SizeOfImage, the import directory.
        *(base as *mut u16) = 0x5A4D;
        *((base + 0x3C) as *mut u32) = 0x80;
        *((base + 0x80) as *mut u32) = 0x4550;
        *((base + 0x80 + 0x50) as *mut u32) = SIZE as u32;
        *((base + 0x80 + 0x18 + 0x78) as *mut u32) = 0x10_0000;
        // One import: GameInput.dll, its slot filled with our GameInputCreate.
        let d = base + 0x10_0000;
        *((d + 12) as *mut u32) = 0x10_0100;
        *((d + 16) as *mut u32) = 0x10_0200;
        std::ptr::copy_nonoverlapping(b"GameInput.dll\0".as_ptr(), (base + 0x10_0100) as *mut u8, 14);
        *((base + 0x10_0200) as *mut usize) = fake_create as *const () as usize;
        // The cheat table's two checked pointers.
        let table = (base + CHEAT_TABLE) as *mut usize;
        *table.add(8) = base + 0x301_3300;
        *table.add(15) = base + 0x301_3470;
        // The fake interface's GetCurrentReading.
        let vtable = &raw mut FAKE_VTABLE as *mut usize;
        *vtable.add(4) = fake_reading as *const () as usize;

        assert_eq!(crate::start::find_title_for_test(), Some(base));
        assert!(crate::start::hook_input_for_test(base));
        // Twice is the same as once.
        assert!(crate::start::hook_input_for_test(base));
        assert_ne!(*vtable.add(4), fake_reading as *const () as usize, "the slot now leads through the menu");
        let reading = std::mem::transmute::<usize, extern "system" fn(usize, u32, usize, usize) -> i32>(*vtable.add(4));
        assert_eq!(reading(0, 5, 0, 7), 12, "the game's own reading is passed on unchanged");
        assert_eq!(READS.load(Ordering::Relaxed), 1);
    }
}

/// `MANDYMENU_SHOT=<file.bmp>`: the box as the menu would draw it, to look at.
#[test]
fn the_box_can_be_drawn() {
    use windows_sys::Win32::Graphics::Gdi::*;
    let lines: Vec<String> = [
        "MANDYMENU",
        "CHARACTERS",
        "BECOME JASON                   ",
        "BECOME LUCIA",
        "MANDY",
        "SPAWN MANDY NEXT TO ME",
        "MANDY OUTFITS                  >",
        "MANDY MODE ON",
        "SOFT SWAP FOR LUCIA",
        "",
        "",
        "",
        "SPAWNED A MANDY",
        "DEL SELECT  INS BACK        3/14",
        "DEVELOPED BY TSUREMEN",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let height = 22;
    // SAFETY: GDI objects of our own, freed below.
    unsafe {
        let (line, width) = crate::overlay::cell_for_test(height);
        let pad = height / 2;
        let (w, h) = (32 * width + 2 * pad, lines.len() as i32 * line + 2 * pad);
        let screen = GetDC(std::ptr::null_mut());
        let memory = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(memory, bitmap);
        crate::overlay::draw_for_test(memory, w, h, height, &Some((lines, 4)));
        SelectObject(memory, old);
        if let Some(path) = std::env::var_os("MANDYMENU_SHOT") {
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
            info.bmiHeader.biWidth = w;
            info.bmiHeader.biHeight = h;
            info.bmiHeader.biPlanes = 1;
            info.bmiHeader.biBitCount = 32;
            let mut pixels = vec![0u8; (w * h * 4) as usize];
            GetDIBits(memory, bitmap, 0, h as u32, pixels.as_mut_ptr().cast(), &mut info, DIB_RGB_COLORS);
            let mut file = Vec::new();
            file.extend(b"BM");
            file.extend(((54 + pixels.len()) as u32).to_le_bytes());
            file.extend([0u8; 4]);
            file.extend(54u32.to_le_bytes());
            file.extend(40u32.to_le_bytes());
            file.extend(w.to_le_bytes());
            file.extend(h.to_le_bytes());
            file.extend(1u16.to_le_bytes());
            file.extend(32u16.to_le_bytes());
            file.extend([0u8; 24]);
            file.extend(&pixels);
            std::fs::write(path, file).unwrap();
        }
        DeleteObject(bitmap);
        DeleteDC(memory);
        ReleaseDC(std::ptr::null_mut(), screen);
        assert!(w > 200 && h > 200, "box {w}x{h}");
    }
}
