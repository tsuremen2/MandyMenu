//! The system's own xinput1_4.dll, which this DLL stands in for: every
//! export is passed on to it, so the emulator's pad input is unchanged.

use std::ffi::c_void;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

/// What XInput answers for a pad slot with nothing in it.
const ERROR_DEVICE_NOT_CONNECTED: u32 = 1167;

/// The system's xinput1_4.dll, from the system folder by full path (never
/// this folder, which has us under that name). 0 when it could not be loaded.
fn system() -> HMODULE {
    static MODULE: OnceLock<usize> = OnceLock::new();
    *MODULE.get_or_init(|| {
        let mut dir = [0u16; 260];
        // SAFETY: the buffer and its length.
        let n = unsafe { GetSystemDirectoryW(dir.as_mut_ptr(), dir.len() as u32) } as usize;
        if n == 0 || n >= dir.len() {
            return 0;
        }
        let mut path: Vec<u16> = dir[..n].to_vec();
        path.extend("\\xinput1_4.dll".encode_utf16());
        path.push(0);
        // SAFETY: a terminated path.
        unsafe { LoadLibraryW(path.as_ptr()) as usize }
    }) as HMODULE
}

/// The system function by name, or by ordinal when `name` is `None`.
fn function(name: Option<&[u8]>, ordinal: u16) -> Option<unsafe extern "system" fn() -> isize> {
    let module = system();
    if module.is_null() {
        return None;
    }
    let what = name.map_or(ordinal as usize as *const u8, <[u8]>::as_ptr);
    // SAFETY: a loaded module and a terminated name or an ordinal.
    unsafe { GetProcAddress(module, what) }
}

macro_rules! forward {
    ($(#[$m:meta])* $export:ident, $name:expr, $ordinal:expr, ($($arg:ident: $ty:ty),*), $none:expr) => {
        $(#[$m])*
        #[unsafe(no_mangle)]
        pub extern "system" fn $export($($arg: $ty),*) -> u32 {
            static FOUND: OnceLock<usize> = OnceLock::new();
            let at = *FOUND.get_or_init(|| function($name, $ordinal).map_or(0, |f| f as usize));
            if at == 0 {
                return $none;
            }
            // SAFETY: the system function of this export, with its own arguments.
            unsafe { std::mem::transmute::<usize, unsafe extern "system" fn($($ty),*) -> u32>(at)($($arg),*) }
        }
    };
}

forward!(XInputGetState, Some(b"XInputGetState\0"), 2, (user: u32, state: *mut c_void), ERROR_DEVICE_NOT_CONNECTED);
forward!(XInputSetState, Some(b"XInputSetState\0"), 3, (user: u32, vibration: *mut c_void), ERROR_DEVICE_NOT_CONNECTED);
forward!(
    XInputGetCapabilities,
    Some(b"XInputGetCapabilities\0"),
    4,
    (user: u32, flags: u32, capabilities: *mut c_void),
    ERROR_DEVICE_NOT_CONNECTED
);
forward!(
    XInputGetBatteryInformation,
    Some(b"XInputGetBatteryInformation\0"),
    7,
    (user: u32, kind: u32, information: *mut c_void),
    ERROR_DEVICE_NOT_CONNECTED
);
forward!(
    XInputGetKeystroke,
    Some(b"XInputGetKeystroke\0"),
    8,
    (user: u32, reserved: u32, keystroke: *mut c_void),
    ERROR_DEVICE_NOT_CONNECTED
);
forward!(
    XInputGetAudioDeviceIds,
    Some(b"XInputGetAudioDeviceIds\0"),
    10,
    (user: u32, render: *mut u16, render_count: *mut u32, capture: *mut u16, capture_count: *mut u32),
    ERROR_DEVICE_NOT_CONNECTED
);
forward!(
    /// Ordinal 100 (the state with the guide button).
    mandymenu_xinput_100, None, 100, (user: u32, state: *mut c_void), ERROR_DEVICE_NOT_CONNECTED
);
forward!(
    /// Ordinal 101 (wait for the guide button).
    mandymenu_xinput_101, None, 101, (user: u32, flags: u32, listen: *mut c_void), ERROR_DEVICE_NOT_CONNECTED
);
forward!(
    /// Ordinal 102 (stop waiting for it).
    mandymenu_xinput_102, None, 102, (user: u32), ERROR_DEVICE_NOT_CONNECTED
);
forward!(
    /// Ordinal 103 (switch a pad off).
    mandymenu_xinput_103, None, 103, (user: u32), ERROR_DEVICE_NOT_CONNECTED
);
forward!(
    /// Ordinal 104 (bus information).
    mandymenu_xinput_104, None, 104, (user: u32, information: *mut c_void), ERROR_DEVICE_NOT_CONNECTED
);
forward!(
    /// Ordinal 108 (capabilities, extended).
    mandymenu_xinput_108,
    None,
    108,
    (version: u32, user: u32, flags: u32, capabilities: *mut c_void),
    ERROR_DEVICE_NOT_CONNECTED
);

/// `XInputEnable` returns nothing.
#[unsafe(no_mangle)]
pub extern "system" fn XInputEnable(enable: i32) {
    static FOUND: OnceLock<usize> = OnceLock::new();
    let at = *FOUND.get_or_init(|| function(Some(b"XInputEnable\0"), 5).map_or(0, |f| f as usize));
    if at != 0 {
        // SAFETY: the system function, with its own argument.
        unsafe { std::mem::transmute::<usize, unsafe extern "system" fn(i32)>(at)(enable) }
    }
}
