//! The menu's box, drawn in a window of our own over the game's: no hook in
//! the emulator's renderer, so it works whatever a VIctory build draws with.
//! The window is click-through, never takes the focus, and shows only while
//! the game's window is in front.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// What the menu shows: its lines and the chosen one, `None` when closed.
type Shown = Option<(Vec<String>, usize)>;

static MENU: Mutex<(Shown, bool)> = Mutex::new((None, false));
/// The box's window and the game's (0 until found).
static OVERLAY: AtomicUsize = AtomicUsize::new(0);
static GAME: AtomicUsize = AtomicUsize::new(0);
static VISIBLE: AtomicBool = AtomicBool::new(false);
/// Where and how big the box was last put: x, y, width, height, font height.
static PLACED: Mutex<[i32; 5]> = Mutex::new([0; 5]);

/// The menu's box: what `spawn.rs` calls (as the emulator's own panel).
pub fn panel_menu(lines: Shown) {
    let mut menu = MENU.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if menu.0 != lines {
        *menu = (lines, true);
    }
}

const BACKGROUND: u32 = rgb(24, 20, 32);
const ACCENT: u32 = rgb(255, 95, 170);
const ON_ACCENT: u32 = rgb(24, 12, 24);
const TEXT: u32 = rgb(236, 234, 242);
const DIM: u32 = rgb(150, 140, 162);
const NOTE: u32 = rgb(255, 214, 120);
/// The box's characters a line (the panel's `MENU_COLUMNS`).
const COLUMNS: i32 = 32;

const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Starts the box's window on a thread of its own.
pub fn start() {
    std::thread::Builder::new()
        .name("mandymenu-overlay".into())
        .spawn(|| {
            // SAFETY: the window's own thread, which runs its messages.
            unsafe { run() }
        })
        .ok();
}

unsafe fn run() {
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        let class = wide("MandyMenuOverlay");
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(window_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
        };
        RegisterClassW(&wc);
        let title = wide("MandyMenu");
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            tracing::warn!("mandymenu: the box's window could not be made");
            return;
        }
        SetLayeredWindowAttributes(hwnd, 0, 235, LWA_ALPHA);
        OVERLAY.store(hwnd as usize, Ordering::Relaxed);
        SetTimer(hwnd, 1, 33, None);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_TIMER => {
                step(hwnd);
                0
            }
            WM_PAINT => {
                paint(hwnd);
                0
            }
            WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// Is `hwnd` a top-level window of this process that could be the game's?
unsafe fn ours(hwnd: HWND) -> bool {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        pid == GetCurrentProcessId() && hwnd as usize != OVERLAY.load(Ordering::Relaxed) && IsWindowVisible(hwnd) != 0
    }
}

/// The game's window: this process's largest visible one, not a console.
unsafe fn game_window() -> HWND {
    unsafe {
        let known = GAME.load(Ordering::Relaxed) as HWND;
        if !known.is_null() && IsWindow(known) != 0 && ours(known) {
            return known;
        }
        unsafe extern "system" fn each(hwnd: HWND, best: LPARAM) -> i32 {
            unsafe {
                let best = &mut *(best as *mut (HWND, i64));
                if !ours(hwnd) {
                    return 1;
                }
                let mut name = [0u16; 64];
                let n = GetClassNameW(hwnd, name.as_mut_ptr(), name.len() as i32).max(0) as usize;
                let class = String::from_utf16_lossy(&name[..n]);
                if class == "ConsoleWindowClass" || class == "PseudoConsoleWindow" {
                    return 1;
                }
                let mut r: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut r);
                let area = i64::from(r.right - r.left) * i64::from(r.bottom - r.top);
                if area > best.1 {
                    *best = (hwnd, area);
                }
                1
            }
        }
        let mut best: (HWND, i64) = (std::ptr::null_mut(), 0);
        EnumWindows(Some(each), &mut best as *mut _ as LPARAM);
        GAME.store(best.0 as usize, Ordering::Relaxed);
        best.0
    }
}

/// A line's height and a character's width at a font height.
unsafe fn cell(height: i32) -> (i32, i32) {
    unsafe {
        let dc = GetDC(std::ptr::null_mut());
        let font = font(height);
        let old = SelectObject(dc, font);
        let mut tm: TEXTMETRICW = std::mem::zeroed();
        GetTextMetricsW(dc, &mut tm);
        SelectObject(dc, old);
        DeleteObject(font);
        ReleaseDC(std::ptr::null_mut(), dc);
        (tm.tmHeight + tm.tmExternalLeading, tm.tmAveCharWidth.max(1))
    }
}

unsafe fn font(height: i32) -> HFONT {
    let face = wide("Consolas");
    unsafe {
        CreateFontW(
            -height,
            0,
            0,
            0,
            FW_BOLD as i32,
            0,
            0,
            0,
            u32::from(DEFAULT_CHARSET),
            u32::from(OUT_DEFAULT_PRECIS),
            u32::from(CLIP_DEFAULT_PRECIS),
            u32::from(CLEARTYPE_QUALITY),
            (FIXED_PITCH | FF_MODERN) as u32,
            face.as_ptr(),
        )
    }
}

/// Shows, places or hides the box for what the menu shows now.
unsafe fn step(hwnd: HWND) {
    unsafe {
        let (lines, dirty) = {
            let mut menu = MENU.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let dirty = std::mem::replace(&mut menu.1, false);
            (menu.0.as_ref().map(|(l, _)| l.len()), dirty)
        };
        let game = game_window();
        let front = !game.is_null() && {
            let fg = GetForegroundWindow();
            !fg.is_null() && ours(fg) && IsIconic(game) == 0
        };
        let Some(count) = lines.filter(|_| front) else {
            if VISIBLE.swap(false, Ordering::Relaxed) {
                ShowWindow(hwnd, SW_HIDE);
            }
            return;
        };
        let mut client: RECT = std::mem::zeroed();
        GetClientRect(game, &mut client);
        let mut at = POINT { x: 0, y: 0 };
        ClientToScreen(game, &mut at);
        let height = ((client.bottom - client.top) / 40).clamp(14, 36);
        let (line, width) = cell(height);
        let pad = height / 2;
        let place = [
            at.x + height * 2,
            at.y + height * 2,
            COLUMNS * width + 2 * pad,
            count as i32 * line + 2 * pad,
            height,
        ];
        let moved = {
            let mut placed = PLACED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut *placed, place) != place
        };
        if moved || !VISIBLE.load(Ordering::Relaxed) {
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                place[0],
                place[1],
                place[2],
                place[3],
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            VISIBLE.store(true, Ordering::Relaxed);
        }
        if moved || dirty {
            InvalidateRect(hwnd, std::ptr::null(), 0);
        }
    }
}

unsafe fn paint(hwnd: HWND) {
    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let dc = BeginPaint(hwnd, &mut ps);
        let mut r: RECT = std::mem::zeroed();
        GetClientRect(hwnd, &mut r);
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        // Drawn off screen first, then copied: no flicker.
        let memory = CreateCompatibleDC(dc);
        let bitmap = CreateCompatibleBitmap(dc, w.max(1), h.max(1));
        let old_bitmap = SelectObject(memory, bitmap);
        let shown = MENU.lock().unwrap_or_else(std::sync::PoisonError::into_inner).0.clone();
        let height = PLACED.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[4].max(14);
        draw(memory, w, h, height, &shown);
        BitBlt(dc, 0, 0, w, h, memory, 0, 0, SRCCOPY);
        SelectObject(memory, old_bitmap);
        DeleteObject(bitmap);
        DeleteDC(memory);
        EndPaint(hwnd, &ps);
    }
}

/// The box's picture: background, the lines, the chosen one on a band.
unsafe fn draw(memory: HDC, w: i32, h: i32, height: i32, shown: &Shown) {
    unsafe {
        let background = CreateSolidBrush(BACKGROUND);
        FillRect(memory, &RECT { left: 0, top: 0, right: w, bottom: h }, background);
        DeleteObject(background);
        if let Some((lines, chosen)) = shown {
            let (line, _) = cell(height);
            let pad = height / 2;
            let font = font(height);
            let old_font = SelectObject(memory, font);
            SetBkMode(memory, TRANSPARENT as _);
            let (last, chosen) = (lines.len(), *chosen);
            for (i, text) in lines.iter().enumerate() {
                let y = pad + i as i32 * line;
                let color = if i == chosen {
                    let band = RECT { left: 0, top: y, right: w, bottom: y + line };
                    let brush = CreateSolidBrush(ACCENT);
                    FillRect(memory, &band, brush);
                    DeleteObject(brush);
                    ON_ACCENT
                } else if i == 0 {
                    ACCENT
                } else if last >= 3 && i == last - 3 {
                    NOTE
                } else if last >= 2 && i >= last - 2 {
                    DIM
                } else {
                    TEXT
                };
                SetTextColor(memory, color);
                let text: Vec<u16> = text.encode_utf16().collect();
                TextOutW(memory, pad, y, text.as_ptr(), text.len() as i32);
            }
            SelectObject(memory, old_font);
            DeleteObject(font);
        }
    }
}

/// For the focus check: is a window of this process in front?
pub fn focused() -> bool {
    // SAFETY: plain queries.
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, &mut pid);
        pid == GetCurrentProcessId()
    }
}

#[cfg(test)]
pub(crate) unsafe fn cell_for_test(height: i32) -> (i32, i32) {
    // SAFETY: as cell.
    unsafe { cell(height) }
}

#[cfg(test)]
pub(crate) unsafe fn draw_for_test(memory: HDC, w: i32, h: i32, height: i32, shown: &Shown) {
    // SAFETY: as draw.
    unsafe { draw(memory, w, h, height, shown) }
}
