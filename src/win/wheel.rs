//! Mouse wheel for the big map on Windows.
//!
//! The big map never takes the keyboard focus (SCUM has to keep it), and
//! Windows sends WM_MOUSEWHEEL to the focused window, not to the one under
//! the cursor. So SCUM got every wheel turn and our map never zoomed. A
//! low-level mouse hook catches the turn while the cursor is over a visible
//! part of the big map, hands it to that window and keeps it from SCUM.
//! Everywhere else (transparent parts, no map open) SCUM gets it unchanged.

use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::thread;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, PostMessageW, SetWindowsHookExW, WindowFromPoint, MSG, MSLLHOOKSTRUCT, WH_MOUSE_LL,
    WM_MOUSEWHEEL,
};

/// The big map's window while it is open, else null.
static MAP: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

/// Tells the hook which window the big map is (`None`: closed).
pub fn set_map(hwnd: Option<HWND>) {
    MAP.store(hwnd.unwrap_or(null_mut()), Ordering::SeqCst);
}

/// The WM_MOUSEWHEEL parameters for a turn of `mouse_data` (high word:
/// signed delta) at screen point (x, y).
fn wheel_params(mouse_data: u32, x: i32, y: i32) -> (WPARAM, LPARAM) {
    let wparam = (mouse_data & 0xFFFF_0000) as WPARAM;
    let lparam = (((y as u16 as u32) << 16) | x as u16 as u32) as i32 as LPARAM;
    (wparam, lparam)
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && wparam as u32 == WM_MOUSEWHEEL {
        let map = MAP.load(Ordering::SeqCst);
        if !map.is_null() {
            // SAFETY: for WH_MOUSE_LL, lparam points to an MSLLHOOKSTRUCT.
            let info = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
            // Fully transparent pixels of a layered window are not hit, so
            // this is the map only where it shows something.
            // SAFETY: a plain point query.
            if unsafe { WindowFromPoint(info.pt) } == map {
                let (wp, lp) = wheel_params(info.mouseData, info.pt.x, info.pt.y);
                // SAFETY: posting to our own window; the overlay thread handles it.
                unsafe { PostMessageW(map, WM_MOUSEWHEEL, wp, lp) };
                // Swallowed: SCUM must not zoom its own view as well.
                return 1;
            }
        }
    }
    // SAFETY: passing the hook arguments on unchanged.
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

/// Installs the hook in its own thread, so a busy overlay frame never
/// delays the mouse for the whole system.
pub fn start() {
    thread::spawn(|| {
        // SAFETY: the hook procedure lives for the whole program; the message
        // loop below keeps it running in this thread.
        unsafe {
            let hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), GetModuleHandleW(std::ptr::null()), 0);
            if hook.is_null() {
                eprintln!("wheel: cannot install the mouse hook, the big map only zooms with the buttons and keys");
                return;
            }
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::wheel_params;

    #[test]
    fn keeps_delta_and_negative_screen_points() {
        // One notch towards the user (-120) at (-1500, 200) on a left monitor.
        let data = ((-120i16 as u16 as u32) << 16) | 0x1234;
        let (wp, lp) = wheel_params(data, -1500, 200);
        assert_eq!(((wp >> 16) & 0xFFFF) as i16, -120);
        assert_eq!((lp & 0xFFFF) as i16, -1500);
        assert_eq!(((lp >> 16) & 0xFFFF) as i16, 200);
    }
}
