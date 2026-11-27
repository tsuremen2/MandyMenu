//! MandyMenu's box with `menu` or `diagnostics`; only drawn while open.
//! With `diagnostics`, also the run's numbers on the picture (`VICTORY_PANEL=1`; off by
//! default; F3 shows and hides it while our window has the focus): white
//! text on a black box in the upper left corner of what is shown, so that a
//! screenshot carries them, with what it costs itself on the submitting
//! thread. Made again twice a second from the counters of
//! the frame-rate line, memory and textures; a frame itself only copies the
//! box out of a buffer in the card's memory. Copied onto the swap chain's
//! buffer, behind the title's picture: saved frames and the frame recorder
//! see the title's own.

#[cfg(feature = "diagnostics")]
use std::sync::OnceLock;
#[cfg(feature = "diagnostics")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "diagnostics")]
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
#[cfg(feature = "diagnostics")]
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F3};
#[cfg(feature = "diagnostics")]
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

use super::{Host, HostList, transition};

/// How often the numbers change.
#[cfg(feature = "diagnostics")]
const EVERY: Duration = Duration::from_millis(500);

/// A character's dots, and with the space beside and below it.
const GLYPH: (u32, u32) = (5, 7);
const CELL: (u32, u32) = (6, 9);
/// Characters in a line, lines, and the box's rim in dots.
#[cfg(feature = "diagnostics")]
const COLUMNS: u32 = 40;
#[cfg(feature = "diagnostics")]
const LINES: u32 = 9;

/// A box's size in characters.
#[derive(Clone, Copy, PartialEq)]
struct Shape {
    columns: u32,
    lines: u32,
}

/// The numbers' box, and a menu's ([`menu`]): narrower and taller.
#[cfg(feature = "diagnostics")]
const NUMBERS: Shape = Shape { columns: COLUMNS, lines: LINES };
pub const MENU_COLUMNS: u32 = 32;
pub const MENU_LINES: u32 = 15;
const MENU: Shape = Shape { columns: MENU_COLUMNS, lines: MENU_LINES };
const RIM: u32 = 3;

/// The texts are put into one of these in turn: the card reads the others,
/// at most half a second old.
const UPLOADS: usize = 4;

#[cfg(feature = "diagnostics")]
fn asked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_PANEL"))
}

/// A menu's lines to show in the box in place of the numbers (`None`: no
/// menu), and whether they changed since the presenter last looked.
static MENU_TEXT: std::sync::Mutex<(Option<(Vec<String>, usize)>, bool)> = std::sync::Mutex::new((None, false));

/// Shows `lines` in a box of its own (at most [`MENU_LINES`] of [`MENU_COLUMNS`] characters,
/// upper case, digits, `. / - _ >`), whether or not the panel is on, as a
/// menu: line 0 its title, the last its foot, line `.1` the chosen one.
/// `None` closes it (or gives the box back to the numbers with diagnostics).
pub fn menu(lines: Option<(Vec<String>, usize)>) {
    let mut menu = MENU_TEXT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if menu.0 != lines {
        *menu = (lines, true);
    }
}

/// Whether it is shown now.
#[cfg(feature = "diagnostics")]
fn shown() -> &'static AtomicBool {
    static SHOWN: OnceLock<AtomicBool> = OnceLock::new();
    SHOWN.get_or_init(|| AtomicBool::new(asked()))
}

/// F3 was pressed since the last call, with one of our windows in front.
#[cfg(feature = "diagnostics")]
fn pressed() -> bool {
    static DOWN: AtomicBool = AtomicBool::new(false);
    // SAFETY: a plain query.
    let down = unsafe { GetAsyncKeyState(i32::from(VK_F3)) } < 0;
    if DOWN.swap(down, Ordering::Relaxed) || !down {
        return false;
    }
    let mut process = 0;
    // SAFETY: plain queries; room for the answer.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    process == std::process::id()
}

/// Seven rows of five dots, the leftmost the highest bit.
#[rustfmt::skip]
const fn glyph(c: u8) -> [u8; 7] {
    match c {
        b'0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        b'1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        b'2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        b'3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        b'4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        b'5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        b'6' => [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        b'7' => [0b11111, 0b00001, 0b00010, 0b00010, 0b00100, 0b00100, 0b00100],
        b'8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        b'9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        b'A' => [0b00100, 0b01010, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001],
        b'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        b'C' => [0b01111, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b01111],
        b'D' => [0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110],
        b'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        b'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        b'G' => [0b01111, 0b10000, 0b10000, 0b10011, 0b10001, 0b10001, 0b01111],
        b'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        b'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        b'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b00010, 0b10010, 0b01100],
        b'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        b'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        b'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        b'N' => [0b10001, 0b11001, 0b11001, 0b10101, 0b10011, 0b10011, 0b10001],
        b'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        b'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        b'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        b'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        b'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        b'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        b'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        b'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        b'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        b'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        b'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        b'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        b'.' => [0, 0, 0, 0, 0, 0b01100, 0b01100],
        b'/' => [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
        b'-' => [0, 0, 0, 0b11111, 0, 0, 0],
        b'_' => [0, 0, 0, 0, 0, 0, 0b11111],
        b'>' => [0b01000, 0b00100, 0b00010, 0b00001, 0b00010, 0b00100, 0b01000],
        b':' => [0, 0b01100, 0b01100, 0, 0b01100, 0b01100, 0],
        b'&' => [0b01100, 0b10010, 0b10100, 0b01000, 0b10101, 0b10010, 0b01101],
        b'(' => [0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010],
        b')' => [0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000],
        b' ' => [0; 7],
        _ => [0b11111, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11111],
    }
}

/// The box's size in pixels, a dot being `scale` of them each way.
const fn size(shape: Shape, scale: u32) -> (u32, u32) {
    if shape.columns == MENU.columns && shape.lines == MENU.lines {
        return (MENU_WIDTH * scale, MENU_HEIGHT * scale);
    }
    ((shape.columns * CELL.0 + 2 * RIM) * scale, (shape.lines * CELL.1 + 2 * RIM) * scale)
}

/// Pixels to a dot for a picture that high: a 720-line screenshot of it
/// shows one and a third.
fn scale(height: u32) -> u32 {
    (height / 540).max(1)
}

/// Whether a dot of the picture of `lines` is white.
#[cfg(feature = "diagnostics")]
fn lit(lines: &[String], shape: Shape, x: u32, y: u32) -> bool {
    let (Some(x), Some(y)) = (x.checked_sub(RIM), y.checked_sub(RIM)) else {
        return false;
    };
    if x % CELL.0 >= GLYPH.0 || y % CELL.1 >= GLYPH.1 || x / CELL.0 >= shape.columns {
        return false;
    }
    let Some(&c) = lines.get((y / CELL.1) as usize).and_then(|l| l.as_bytes().get((x / CELL.0) as usize)) else {
        return false;
    };
    (glyph(c.to_ascii_uppercase())[(y % CELL.1) as usize] >> (GLYPH.0 - 1 - x % CELL.0)) & 1 != 0
}

/// The bytes of a black and a white pixel of a swap chain's format.
fn colours(format: DXGI_FORMAT) -> Option<[&'static [u8]; 2]> {
    Some(match format {
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM => [&[0, 0, 0, 0xFF], &[0xFF; 4]],
        DXGI_FORMAT_R10G10B10A2_UNORM => [&[0, 0, 0, 0xC0], &[0xFF; 4]],
        // Halves of 0 and 1.
        DXGI_FORMAT_R16G16B16A16_FLOAT => [
            &[0, 0, 0, 0, 0, 0, 0, 0x3C],
            &[0, 0x3C, 0, 0x3C, 0, 0x3C, 0, 0x3C],
        ],
        _ => return None,
    })
}

/// The box as rows of `pitch` bytes.
#[cfg(feature = "diagnostics")]
fn painted(lines: &[String], scale: u32, colours: [&[u8]; 2], pitch: usize) -> Vec<u8> {
    let (width, height) = size(NUMBERS, scale);
    let bytes = colours[0].len();
    let mut out = vec![0; pitch * height as usize];
    for y in 0..height / scale {
        let top = pitch * (y * scale) as usize;
        for x in 0..width / scale {
            let colour = colours[usize::from(lit(lines, NUMBERS, x, y))];
            for i in 0..scale {
                let at = top + (x * scale + i) as usize * bytes;
                out[at..at + bytes].copy_from_slice(colour);
            }
        }
        for i in 1..scale as usize {
            out.copy_within(top..top + pitch, top + i * pitch);
        }
    }
    out
}

/// A pixel of that colour (0 to 255 a channel) in a swap chain's format.
fn pixel(format: DXGI_FORMAT, [r, g, b]: [u8; 3]) -> Vec<u8> {
    // A half float of 0 to 1.
    let half = |c: u8| -> [u8; 2] {
        let bits = (f32::from(c) / 255.0).to_bits();
        let exponent = ((bits >> 23) & 0xFF) as i32 - 127 + 15;
        let value = if c == 0 || exponent <= 0 { 0 } else { ((exponent as u32) << 10 | (bits >> 13) & 0x3FF) as u16 };
        value.to_le_bytes()
    };
    match format {
        DXGI_FORMAT_B8G8R8A8_UNORM => vec![b, g, r, 0xFF],
        DXGI_FORMAT_R10G10B10A2_UNORM => {
            let ten = |c: u8| u32::from(c) * 1023 / 255;
            (ten(r) | ten(g) << 10 | ten(b) << 20 | 3 << 30).to_le_bytes().to_vec()
        }
        DXGI_FORMAT_R16G16B16A16_FLOAT => [half(r), half(g), half(b), [0, 0x3C]].concat(),
        _ => vec![r, g, b, 0xFF],
    }
}

/// MandyMenu's box, in dots (each `scale` pixels each way), top to bottom:
/// the brand (line 0, three times the size), the screen's name (line 1,
/// underlined), [`MENU_ROWS`] items, the note, the keys and the credit.
const PAD: u32 = 6;
const BRAND: u32 = 29;
const SUBTITLE: u32 = 13;
const ROW: u32 = 11;
const CREDIT: u32 = 13;
const BOTTOM: u32 = 3;
const MENU_ROWS: u32 = MENU_LINES - 5;
const MENU_WIDTH: u32 = MENU_COLUMNS * CELL.0 + 2 * PAD;
const MENU_HEIGHT: u32 = BRAND + SUBTITLE + (MENU_ROWS + 2) * ROW + CREDIT + BOTTOM;
/// Where the item rows begin.
const ITEMS_TOP: u32 = BRAND + SUBTITLE;

/// Its colours: the panel, the brand's pink and its shadow, text, the
/// chosen row's text, the note's grey, the credit's blue-grey.
const MENU_PALETTE: [[u8; 3]; 7] =
    [[12, 12, 16], [232, 70, 143], [110, 20, 65], [240, 240, 240], [12, 12, 16], [150, 150, 150], [150, 160, 215]];
const BACKGROUND: u8 = 0;
const PINK: u8 = 1;
const SHADOW: u8 = 2;
const WHITE: u8 = 3;
const DARK: u8 = 4;
const GREY: u8 = 5;
const BLUE_GREY: u8 = 6;

/// Writes `text` into `dots` (`width` a row) at (`x`, `y`), each of the
/// font's dots `mag` of them each way, in palette colour `colour`.
fn stamp(dots: &mut [u8], width: u32, text: &str, (x, y): (u32, u32), mag: u32, colour: u8) {
    for (i, c) in text.bytes().enumerate() {
        let left = x + i as u32 * CELL.0 * mag;
        for (row, bits) in glyph(c.to_ascii_uppercase()).iter().enumerate() {
            for column in 0..GLYPH.0 {
                if (bits >> (GLYPH.0 - 1 - column)) & 1 == 0 {
                    continue;
                }
                for dy in 0..mag {
                    for dx in 0..mag {
                        let (px, py) = (left + column * mag + dx, y + row as u32 * mag + dy);
                        if px < width {
                            if let Some(dot) = dots.get_mut((py * width + px) as usize) {
                                *dot = colour;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Fills a rectangle of `dots` with palette colour `colour`.
fn fill(dots: &mut [u8], width: u32, (x0, x1): (u32, u32), (y0, y1): (u32, u32), colour: u8) {
    for y in y0..y1 {
        for x in x0..x1.min(width) {
            if let Some(dot) = dots.get_mut((y * width + x) as usize) {
                *dot = colour;
            }
        }
    }
}

/// The menu's picture in palette colours, a byte a dot.
fn menu_dots(lines: &[String], chosen: usize) -> Vec<u8> {
    let line = |i: usize| lines.get(i).map_or("", String::as_str);
    let mut dots = vec![BACKGROUND; (MENU_WIDTH * MENU_HEIGHT) as usize];
    let w = MENU_WIDTH;
    // The brand, with its shadow a dot down and right.
    stamp(&mut dots, w, line(0), (PAD + 1, 5), 3, SHADOW);
    stamp(&mut dots, w, line(0), (PAD, 4), 3, PINK);
    // The screen's name, underlined.
    stamp(&mut dots, w, line(1), (PAD, BRAND + 2), 1, PINK);
    fill(&mut dots, w, (PAD, w - PAD), (BRAND + SUBTITLE - 2, BRAND + SUBTITLE), PINK);
    // The items; the chosen one a white bar with dark text.
    for row in 0..MENU_ROWS {
        let i = 2 + row as usize;
        let top = ITEMS_TOP + row * ROW;
        let colour = if i == chosen {
            fill(&mut dots, w, (3, w - 3), (top, top + ROW), WHITE);
            DARK
        } else {
            WHITE
        };
        stamp(&mut dots, w, line(i), (PAD, top + 2), 1, colour);
    }
    let after = 2 + MENU_ROWS as usize;
    let top = ITEMS_TOP + MENU_ROWS * ROW;
    stamp(&mut dots, w, line(after), (PAD, top + 2), 1, GREY);
    stamp(&mut dots, w, line(after + 1), (PAD, top + ROW + 2), 1, WHITE);
    // The credit, in the middle.
    let credit = line(after + 2).trim();
    let wide = (credit.len() as u32 * CELL.0).saturating_sub(CELL.0 - GLYPH.0);
    stamp(&mut dots, w, credit, (w.saturating_sub(wide) / 2, top + 2 * ROW + 3), 1, BLUE_GREY);
    dots
}

/// The box as a menu (rows of `pitch` bytes), as [`menu_dots`] lays it out.
fn painted_menu(lines: &[String], chosen: usize, scale: u32, format: DXGI_FORMAT, pitch: usize) -> Vec<u8> {
    let palette: Vec<Vec<u8>> = MENU_PALETTE.iter().map(|&c| pixel(format, c)).collect();
    let dots = menu_dots(lines, chosen);
    let (width, height) = size(MENU, scale);
    let bytes = palette[0].len();
    let mut out = vec![0; pitch * height as usize];
    for y in 0..height / scale {
        let top = pitch * (y * scale) as usize;
        for x in 0..width / scale {
            let colour = &palette[usize::from(dots[(y * MENU_WIDTH + x) as usize])];
            for i in 0..scale {
                let at = top + (x * scale + i) as usize * bytes;
                out[at..at + bytes].copy_from_slice(colour);
            }
        }
        for i in 1..scale as usize {
            out.copy_within(top..top + pitch, top + i * pitch);
        }
    }
    out
}

/// The counters read for it. Timing and draw counters are cumulative;
/// the other diagnostics still go back to 0 with the frame-rate line.
/// This reader keeps its own baseline for both kinds.
#[cfg(feature = "diagnostics")]
#[derive(Clone, Copy, Default)]
struct Counters([u64; COUNTERS]);

#[cfg(feature = "diagnostics")]
const COUNTERS: usize = 11;

#[cfg(feature = "diagnostics")]
impl Counters {
    fn now() -> Counters {
        use super::{CARD_CLOCK_US, COPY_BACK, PREPARING};
        use crate::copystat::{C, peek};
        let get = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
        Counters([
            super::worked(),
            get(&CARD_CLOCK_US[0]),
            get(&CARD_CLOCK_US[1]),
            get(&CARD_CLOCK_US[2]),
            get(&PREPARING[3]),
            get(&COPY_BACK[0]),
            get(&COPY_BACK[1]),
            get(&crate::shadow::CARD_STATS[0]),
            crate::draw::dropped_now(),
            peek(C::RecordNs),
            crate::draw::drawn(),
        ])
    }

    /// What came since `before`, per frame.
    fn since(self, before: Counters, frames: f64) -> [f64; COUNTERS] {
        let mut out = [0.0; COUNTERS];
        for (i, out) in out.iter_mut().enumerate() {
            let (was, is) = (before.0[i], self.0[i]);
            *out = if is >= was { is - was } else { is } as f64 / frames;
        }
        out
    }
}

/// The text. `c`: [`Counters`] per frame, `ms` a frame's time, `worst` the
/// longest frame's, `cost` what this takes of a frame, in microseconds.
#[cfg(feature = "diagnostics")]
fn text(c: &[f64; COUNTERS], ms: f64, worst: f64, cost: f64, host: &Host) -> Vec<String> {
    let gb = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
    let (working, private) = crate::copystat::process_memory();
    let [budget, used, _, shared] = host.video_memory().unwrap_or_default();
    let idle = (c[1] / 1e3).min(ms);
    vec![
        format!("FPS {:.1}  FRAME {ms:.1} MS  LONGEST {worst:.0}", 1e3 / ms.max(0.001)),
        format!("DRAWS {:.0}  DROPPED {:.0}", c[10], c[8]),
        format!("SUBMIT BUSY {:.1}  WAITS FOR GPU {:.1}", c[0] / 1e3, c[3] / 1e3),
        format!("GPU BUSY {:.1}  IDLE BEHIND US {:.1}", ms - idle, c[2] / 1e3),
        format!("RECORDING {:.0} MS  COPY BACK {:.1}", c[9] / 1e6, c[5] / 1e3),
        format!("MB UP {:.0}  TEXTURES {:.0}  BACK {:.0}", c[7] / 1e6, c[4] / 1e6, c[6] / 1e6),
        format!("RAM {:.1} GB  IN MEMORY {:.1}", gb(private), gb(working)),
        format!("VRAM {:.1}/{:.1} GB  SHARED {:.1}", gb(used), gb(budget), gb(shared)),
        format!("THIS PANEL {:.0} US A FRAME", cost),
    ]
}

/// The buffers of a box that size and format.
struct Buffers {
    format: DXGI_FORMAT,
    scale: u32,
    pitch: u32,
    uploads: Vec<(ID3D12Resource, *mut u8)>,
    card: ID3D12Resource,
    /// The upload written last.
    turn: usize,
    /// It is not in the card's buffer yet.
    fresh: bool,
}

// SAFETY: free-threaded resources, and memory only written under the presenter's lock.
unsafe impl Send for Buffers {}

impl Buffers {
    fn new(host: &Host, format: DXGI_FORMAT, scale: u32, shape: Shape) -> Option<Buffers> {
        let (width, height) = size(shape, scale);
        let pitch = (width * colours(format)?[0].len() as u32).next_multiple_of(256);
        let bytes = u64::from(pitch) * u64::from(height);
        let uploads = (0..UPLOADS).map(|_| host.upload_buffer(bytes)).collect::<Option<Vec<_>>>()?;
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut card: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a buffer.
        unsafe {
            host.device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut card)
                .ok()?;
        }
        Some(Buffers { format, scale, pitch, uploads, card: card?, turn: 0, fresh: false })
    }

    fn write(&mut self, lines: &[String], menu: Option<usize>) {
        #[cfg(feature = "diagnostics")]
        let Some(colours) = colours(self.format) else { return };
        let picture = match menu {
            Some(chosen) => painted_menu(lines, chosen, self.scale, self.format, self.pitch as usize),
            #[cfg(feature = "diagnostics")]
            None => painted(lines, self.scale, colours, self.pitch as usize),
            #[cfg(not(feature = "diagnostics"))]
            None => return,
        };
        self.turn = (self.turn + 1) % UPLOADS;
        // SAFETY: a mapped upload buffer of the picture's size, which the card read a second or more ago.
        unsafe { std::ptr::copy_nonoverlapping(picture.as_ptr(), self.uploads[self.turn].1, picture.len()) };
        self.fresh = true;
    }
}

/// The panel of a presenter.
pub(super) struct Panel {
    #[cfg(feature = "diagnostics")]
    since: Instant,
    #[cfg(feature = "diagnostics")]
    frames: u32,
    #[cfg(feature = "diagnostics")]
    last: Instant,
    #[cfg(feature = "diagnostics")]
    worst: f64,
    /// What this took since the last text.
    #[cfg(feature = "diagnostics")]
    cost: Duration,
    #[cfg(feature = "diagnostics")]
    before: Counters,
    lines: Vec<String>,
    changed: bool,
    /// The numbers' box and the menu's.
    #[cfg(feature = "diagnostics")]
    buffers: [Option<Buffers>; 2],
    #[cfg(not(feature = "diagnostics"))]
    buffers: [Option<Buffers>; 1],
    failed: bool,
    /// The box shows a menu ([`menu`]), not the numbers.
    menu: bool,
    /// The menu's chosen line.
    chosen: usize,
}

impl Panel {
    pub(super) fn new() -> Panel {
        #[cfg(feature = "diagnostics")]
        let now = Instant::now();
        Panel {
            #[cfg(feature = "diagnostics")]
            since: now,
            #[cfg(feature = "diagnostics")]
            frames: 0,
            #[cfg(feature = "diagnostics")]
            last: now,
            #[cfg(feature = "diagnostics")]
            worst: 0.0,
            #[cfg(feature = "diagnostics")]
            cost: Duration::ZERO,
            #[cfg(feature = "diagnostics")]
            before: Counters::default(),
            lines: Vec::new(),
            changed: false,
            #[cfg(feature = "diagnostics")]
            buffers: [None, None],
            #[cfg(not(feature = "diagnostics"))]
            buffers: [None],
            failed: false,
            menu: false,
            chosen: 0,
        }
    }

    /// A frame was presented; `line`: the reset-on-read diagnostics go back
    /// to 0 right behind this call. Without diagnostics, only menu text is read.
    pub(super) fn frame(&mut self, #[cfg(feature = "diagnostics")] line: bool) {
        #[cfg(feature = "diagnostics")]
        if pressed() {
            shown().fetch_xor(true, Ordering::Relaxed);
        }
        {
            let mut menu = MENU_TEXT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let changed = std::mem::take(&mut menu.1);
            match &menu.0 {
                Some((lines, chosen)) => {
                    if changed || !self.menu {
                        (self.lines, self.changed, self.menu) = (lines.clone(), true, true);
                        self.chosen = *chosen;
                    }
                    #[cfg(feature = "diagnostics")]
                    {
                        self.frames = 0;
                    }
                    return;
                }
                None if self.menu => {
                    // The numbers come back with their next round.
                    (self.menu, self.changed) = (false, true);
                    self.lines.clear();
                }
                None => {}
            }
        }
        #[cfg(feature = "diagnostics")]
        {
            if !shown().load(Ordering::Relaxed) {
                self.frames = 0;
                return;
            }
            let now = Instant::now();
            if self.frames == 0 && now - self.last > 2 * EVERY {
                // (Shown from here on.)
                (self.since, self.last, self.worst, self.before) = (now, now, 0.0, Counters::now());
                self.frames = 0;
            }
            self.frames += 1;
            self.worst = self.worst.max((now - self.last).as_secs_f64() * 1e3);
            self.last = now;
            let elapsed = now - self.since;
            if elapsed < EVERY && !(line && elapsed * 2 >= EVERY) {
                return;
            }
            let Some(host) = super::host() else { return };
            let frames = f64::from(self.frames);
            let counters = Counters::now();
            let c = counters.since(self.before, frames);
            self.before = counters;
            let cost = self.cost.as_secs_f64() * 1e6 / frames;
            self.lines = text(&c, elapsed.as_secs_f64() * 1e3 / frames, self.worst, cost, host);
            self.changed = true;
            (self.since, self.frames, self.worst) = (now, 0, 0.0);
            self.cost = now.elapsed();
        }
    }

    /// Records the copy of the box onto `back`, a buffer of the swap chain of
    /// that size and format in the state to be copied into.
    pub(super) fn draw(
        &mut self,
        host: &Host,
        list: &HostList,
        back: &ID3D12Resource,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
    ) {
        let visible = self.menu;
        #[cfg(feature = "diagnostics")]
        let visible = shown().load(Ordering::Relaxed) || visible;
        if !visible || self.lines.is_empty() || self.failed {
            return;
        }
        #[cfg(feature = "diagnostics")]
        let began = Instant::now();
        // Not the title's: the diagnostics frame recorder leaves it out.
        #[cfg(feature = "diagnostics")]
        let _ours = crate::replay::record::unrecorded();
        let scale = scale(height);
        #[cfg(feature = "diagnostics")]
        let (shape, index) = (if self.menu { MENU } else { NUMBERS }, usize::from(self.menu));
        #[cfg(not(feature = "diagnostics"))]
        let (shape, index) = (MENU, 0);
        let slot = &mut self.buffers[index];
        if slot.as_ref().is_none_or(|b| (b.format, b.scale) != (format, scale)) {
            // (What the card may still read stays: a picture's size changes once or twice in a run.)
            std::mem::forget(slot.take());
            *slot = Buffers::new(host, format, scale, shape);
            self.failed = slot.is_none();
            self.changed = true;
        }
        let Some(buffers) = slot else { return };
        if std::mem::take(&mut self.changed) {
            buffers.write(&self.lines, self.menu.then_some(self.chosen));
        }
        let (w, h) = size(shape, scale);
        let list = &list.list;
        // SAFETY: an open list and live resources; the box lies within both.
        unsafe {
            if std::mem::take(&mut buffers.fresh) {
                list.CopyResource(&buffers.card, &buffers.uploads[buffers.turn].0);
                list.ResourceBarrier(&[transition(
                    &buffers.card,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
            }
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&buffers.card),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: format,
                            Width: w,
                            Height: h,
                            Depth: 1,
                            RowPitch: buffers.pitch,
                        },
                    },
                },
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(back),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let part = D3D12_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: w.min(width),
                bottom: h.min(height),
                back: 1,
            };
            list.CopyTextureRegion(&to, 0, 0, 0, &from, Some(&part));
        }
        #[cfg(feature = "diagnostics")]
        {
            self.cost += began.elapsed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every character the lines use has its own picture, and no two look
    /// alike.
    #[test]
    fn characters_differ() {
        let used: Vec<u8> = (b'0'..=b'9').chain(b'A'..=b'Z').chain(*b"./- >:&()").collect();
        for (i, a) in used.iter().enumerate() {
            assert_ne!(glyph(*a), glyph(b'#'), "{} has a picture", *a as char);
            assert!(glyph(*a).iter().all(|row| row >> GLYPH.0 == 0));
            for b in &used[i + 1..] {
                assert_ne!(glyph(*a), glyph(*b), "{} {}", *a as char, *b as char);
            }
        }
    }

    #[test]
    fn a_menu_is_painted_in_its_colours() {
        let mut lines = vec![String::new(); MENU_LINES as usize];
        (lines[0], lines[1], lines[2], lines[3]) = ("MANDYMENU".into(), "XBOX MENU".into(), "ONE".into(), "TWO".into());
        (lines[12], lines[13], lines[14]) = ("NOTE".into(), "FOOT".into(), "CREDIT".into());
        let format = DXGI_FORMAT_R8G8B8A8_UNORM;
        let (width, height) = size(MENU, 2);
        assert_eq!((width, height), (MENU_WIDTH * 2, MENU_HEIGHT * 2));
        let pitch = (width * 4).next_multiple_of(256) as usize;
        let picture = painted_menu(&lines, 3, 2, format, pitch);
        assert_eq!(picture.len(), pitch * height as usize);
        let at = |x: u32, y: u32| &picture[pitch * (2 * y) as usize + (2 * x) as usize * 4..][..3];
        // The brand's M: its top-left dot, three times the size, is pink.
        assert_eq!(at(PAD, 4), [232, 70, 143]);
        assert_eq!(at(PAD + 2, 6), [232, 70, 143]);
        // The underline, the panel, the chosen row's bar and its dark text.
        assert_eq!(at(MENU_WIDTH / 2, BRAND + SUBTITLE - 1), [232, 70, 143]);
        assert_eq!(at(MENU_WIDTH - 2, ITEMS_TOP + 1), [12, 12, 16]);
        assert_eq!(at(MENU_WIDTH - 4, ITEMS_TOP + ROW + 1), [240, 240, 240]);
        // The T of TWO, chosen: dark on the bar; the O of ONE: white, its corner not lit.
        assert_eq!(at(PAD, ITEMS_TOP + ROW + 2), [12, 12, 16]);
        assert_eq!(at(PAD, ITEMS_TOP + 2), [12, 12, 16]);
        assert_eq!(at(PAD + 1, ITEMS_TOP + 2), [240, 240, 240]);
        // Other formats: the same colours.
        assert_eq!(pixel(DXGI_FORMAT_B8G8R8A8_UNORM, [0, 200, 120]), [120, 200, 0, 255]);
        assert_eq!(pixel(DXGI_FORMAT_R16G16B16A16_FLOAT, [255, 0, 0]), [0, 0x3C, 0, 0, 0, 0, 0, 0x3C]);
        assert_eq!(pixel(DXGI_FORMAT_R10G10B10A2_UNORM, [255, 255, 255]), [0xFF; 4]);
    }

    /// `VICTORY_MENU_PREVIEW=<file.ppm>`: the menu's picture, to look at.
    #[test]
    #[ignore = "writes a picture for the eye"]
    fn menu_preview() {
        let Some(path) = std::env::var_os("VICTORY_MENU_PREVIEW") else { return };
        let text = std::env::var("VICTORY_MENU_PREVIEW_LINES").unwrap_or_default();
        let lines: Vec<String> = text.split('|').map(String::from).collect();
        let chosen = std::env::var("VICTORY_MENU_PREVIEW_CHOSEN").ok().and_then(|c| c.parse().ok()).unwrap_or(1);
        let scale = 2;
        let (width, height) = size(MENU, scale);
        let pitch = (width * 4) as usize;
        let picture = painted_menu(&lines, chosen, scale, DXGI_FORMAT_R8G8B8A8_UNORM, pitch);
        let mut out = format!("P6 {width} {height} 255\n").into_bytes();
        out.extend(picture.chunks(4).flat_map(|p| &p[..3]));
        std::fs::write(path, out).unwrap();
    }

    #[test]
    #[cfg(feature = "diagnostics")]
    fn a_box_is_painted() {
        let lines = vec!["I".to_owned(), " i".to_owned()];
        for scale in [1, 2, 4] {
            let (width, height) = size(NUMBERS, scale);
            let pitch = (width * 4).next_multiple_of(256) as usize;
            let colours = colours(DXGI_FORMAT_R10G10B10A2_UNORM).unwrap();
            let picture = painted(&lines, scale, colours, pitch);
            assert_eq!(picture.len(), pitch * height as usize);
            let at = |x: u32, y: u32| &picture[y as usize * pitch + x as usize * 4..][..4];
            // The rim is black, the first letter's top row lit in its middle.
            assert_eq!(at(0, 0), colours[0]);
            assert_eq!(at((RIM + 2) * scale, RIM * scale), colours[1]);
            assert_eq!(at((RIM + 2) * scale + scale - 1, RIM * scale + scale - 1), colours[1]);
            assert_eq!(at(RIM * scale, RIM * scale), colours[0]);
            // Small letters are shown as capitals, a line and a cell on.
            assert_eq!(at((RIM + CELL.0 + 2) * scale, (RIM + CELL.1) * scale), colours[1]);
            // Nothing past a line's end.
            assert_eq!(at((RIM + CELL.0 * 2 + 2) * scale, (RIM + CELL.1) * scale), colours[0]);
        }
    }

    #[test]
    #[cfg(feature = "diagnostics")]
    fn counters_that_went_back_to_nothing_count_from_there() {
        let (mut a, mut b) = (Counters::default(), Counters::default());
        (a.0[0], b.0[0]) = (10, 30);
        (a.0[1], b.0[1]) = (50, 20);
        let c = b.since(a, 10.0);
        assert_eq!((c[0], c[1]), (2.0, 2.0));
    }
}
