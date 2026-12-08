//! The overlay on Windows: two layered, topmost windows. The minimap ignores
//! the mouse entirely (WS_EX_TRANSPARENT); the big map takes it but never the
//! keyboard focus, so SCUM stays the active window. Fully transparent pixels
//! of a layered window let clicks through, which is how SCUM's own map stays
//! usable below the small hint when zoomed out under 1.0×.
//!
//! SCUM has to run in borderless or windowed mode: nothing can be drawn
//! above an exclusive fullscreen game.

use super::system;
use crate::app::{App, AppEvent, Request};
use crate::config::Config;
use crate::mapctl::{Cursor, PointerInput, PointerKind};
use crate::render::to_argb8888;
use anyhow::{bail, Result};
use std::cell::RefCell;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW, LoadCursorW, PostMessageW,
    PostQuitMessage, RegisterClassExW, SetCursor, SetTimer, SetWindowPos, ShowWindow, TranslateMessage, UpdateLayeredWindow,
    HWND_TOPMOST, IDC_ARROW, IDC_HAND, IDC_SIZEALL, MA_NOACTIVATE, MSG, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER,
    SWP_NOSIZE, SW_SHOWNOACTIVATE, ULW_ALPHA, WM_APP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_SETCURSOR, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const MINIMAP_CLASS: &str = "ScumMiniMap.Minimap";
const MAP_CLASS: &str = "ScumMiniMap.Map";
/// Posted by the settings window: start again with the new keys.
const WM_APP_RESTART: u32 = WM_APP + 1;
/// Not in windows-sys under WindowsAndMessaging.
const WM_MOUSELEAVE: u32 = 0x02A3;
const TICK: Duration = Duration::from_millis(33);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A layered window and the 32-bit picture it shows.
struct Surface {
    hwnd: HWND,
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    width: u32,
    height: u32,
}

impl Surface {
    fn create(class: &str, ex_style: u32, rect: RECT) -> Result<Surface> {
        let class = wide(class);
        let title = wide("SCUM MiniMap");
        // SAFETY: registered class, valid strings; the window belongs to this thread.
        let (hwnd, dc) = unsafe {
            let hwnd = CreateWindowExW(
                ex_style | WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null(),
            );
            if hwnd.is_null() {
                bail!("cannot create the overlay window");
            }
            (hwnd, CreateCompatibleDC(std::ptr::null_mut()))
        };
        Ok(Surface { hwnd, dc, bitmap: std::ptr::null_mut(), old: std::ptr::null_mut(), bits: std::ptr::null_mut(), width: 0, height: 0 })
    }

    /// Shows a premultiplied BGRA picture of `w`×`h` at (x, y) on the screen.
    fn present(&mut self, x: i32, y: i32, w: u32, h: u32, fill: impl FnOnce(&mut [u8])) {
        // SAFETY: the DIB section is owned by this surface and selected into
        // its DC; `bits` covers w*h*4 bytes while the bitmap lives.
        unsafe {
            if (w, h) != (self.width, self.height) || self.bitmap.is_null() {
                let mut info: BITMAPINFO = std::mem::zeroed();
                info.bmiHeader = BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    // Negative: rows from the top, like tiny-skia.
                    biHeight: -(h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..std::mem::zeroed()
                };
                let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
                let bitmap = CreateDIBSection(self.dc, &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
                if bitmap.is_null() || bits.is_null() {
                    return;
                }
                let previous = SelectObject(self.dc, bitmap);
                if self.bitmap.is_null() {
                    self.old = previous;
                } else {
                    DeleteObject(self.bitmap);
                }
                self.bitmap = bitmap;
                self.bits = bits as *mut u8;
                self.width = w;
                self.height = h;
            }
            fill(std::slice::from_raw_parts_mut(self.bits, (w * h * 4) as usize));
            let dst = POINT { x, y };
            let size = SIZE { cx: w as i32, cy: h as i32 };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
            UpdateLayeredWindow(self.hwnd, std::ptr::null_mut(), &dst, &size, self.dc, &src, 0, &blend, ULW_ALPHA);
        }
    }

    fn show(&self) {
        // SAFETY: our own window.
        unsafe {
            ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        }
    }

    /// Games can be topmost too; this puts us back above them.
    fn raise(&self) {
        // SAFETY: our own window.
        unsafe {
            SetWindowPos(self.hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: releasing what `create` and `present` made.
        unsafe {
            if !self.bitmap.is_null() {
                SelectObject(self.dc, self.old);
                DeleteObject(self.bitmap);
            }
            DeleteDC(self.dc);
            windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(self.hwnd);
        }
    }
}

struct Overlay {
    app: App,
    events: Receiver<AppEvent>,
    minimap: Surface,
    minimap_at: (i32, i32),
    map: Option<Surface>,
    map_rect: RECT,
    /// The pointer is over the map (between its first move and WM_MOUSELEAVE).
    pointer_inside: bool,
    game_seen: bool,
    last_game_check: Instant,
    last_raise: Instant,
}

thread_local! {
    static OVERLAY: RefCell<Option<Overlay>> = const { RefCell::new(None) };
}

impl Overlay {
    /// Puts the minimap window at its corner of the named monitor.
    fn place_minimap(&mut self, output: &str) {
        let (rect, found) = system::monitor_rect(output);
        if !output.is_empty() && !found {
            eprintln!("monitor {output:?} not found, using the primary one");
        }
        let (w, h) = self.app.renderer.dimensions();
        let (w, h) = (w as i32, h as i32);
        let c = &self.app.config;
        let x = if c.corner.ends_with("left") { rect.left + c.margin_x } else { rect.right - c.margin_x - w };
        let y = if c.corner.starts_with("bottom") { rect.bottom - c.margin_y - h } else { rect.top + c.margin_y };
        self.minimap_at = (x, y);
        self.app.output = if found { output.to_string() } else { String::new() };
        self.app.minimap_configured();
    }

    fn apply_requests(&mut self) {
        for request in self.app.take_requests() {
            match request {
                Request::PlaceMinimap(output) => self.place_minimap(&output),
                Request::OpenMap(output) => {
                    let (rect, _) = system::monitor_rect(&output);
                    match Surface::create(MAP_CLASS, 0, rect) {
                        Ok(surface) => {
                            surface.show();
                            self.map = Some(surface);
                            self.map_rect = rect;
                            self.pointer_inside = false;
                            self.app.map_configured((rect.right - rect.left) as u32, (rect.bottom - rect.top) as u32);
                        }
                        Err(e) => {
                            eprintln!("{e:#}");
                            self.app.close_map();
                            self.app.take_requests();
                        }
                    }
                }
                Request::CloseMap => self.map = None,
                // Only needed for SCUM's clipboard under XWayland.
                Request::Kick(_) => self.app.kicking = false,
            }
        }
        if self.app.map.is_none() {
            self.map = None;
        }
        super::wheel::set_map(self.map.as_ref().map(|m| m.hwnd));
    }

    fn tick(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            self.app.handle(event);
        }
        self.app.tick();
        self.apply_requests();
        if self.last_game_check.elapsed() >= Duration::from_secs(3) {
            self.last_game_check = Instant::now();
            // Started without SCUM: wait for it; once it ran and ends, end too.
            if crate::game_state::game_running() {
                self.game_seen = true;
            } else if self.game_seen {
                eprintln!("SCUM has ended, so does the minimap");
                self.app.exit = true;
            }
        }
        if self.last_raise.elapsed() >= Duration::from_secs(2) {
            self.last_raise = Instant::now();
            self.minimap.raise();
            if let Some(map) = &self.map {
                map.raise();
            }
        }
        if let (Some(map), Some(pixmap)) = (self.map.as_mut(), self.app.draw_map()) {
            let r = self.map_rect;
            map.present(r.left, r.top, pixmap.width(), pixmap.height(), |out| to_argb8888(&pixmap, out, 1.0));
        }
        if let Some(visible) = self.app.minimap_due() {
            let (w, h) = self.app.renderer.dimensions();
            let (x, y) = self.minimap_at;
            if visible {
                let pixmap = self.app.draw_minimap();
                let opacity = self.app.config.opacity;
                self.minimap.present(x, y, w, h, |out| to_argb8888(&pixmap, out, opacity));
            } else {
                self.minimap.present(x, y, w, h, |out| out.fill(0));
            }
            self.app.minimap_shown(visible);
        }
    }

    fn pointer(&mut self, hwnd: HWND, kind: PointerKind, x: i32, y: i32) {
        let Some(map) = &self.map else { return };
        if map.hwnd != hwnd {
            return;
        }
        let mut inputs = Vec::with_capacity(2);
        if !self.pointer_inside && kind != PointerKind::Leave {
            self.pointer_inside = true;
            let mut track = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
            // SAFETY: our own window, a filled-in TRACKMOUSEEVENT.
            unsafe { TrackMouseEvent(&mut track) };
            inputs.push(PointerInput { x: x as f64, y: y as f64, kind: PointerKind::Enter });
        }
        if kind == PointerKind::Leave {
            self.pointer_inside = false;
        }
        inputs.push(PointerInput { x: x as f64, y: y as f64, kind });
        // SAFETY: capture keeps a drag going when the mouse leaves the window.
        unsafe {
            match kind {
                PointerKind::LeftDown => {
                    SetCapture(hwnd);
                }
                PointerKind::LeftUp => {
                    ReleaseCapture();
                }
                _ => {}
            }
        }
        self.app.map_pointer(&inputs);
        self.apply_requests();
    }

    fn cursor(&self, hwnd: HWND) -> Option<Cursor> {
        let map = self.map.as_ref()?;
        if map.hwnd != hwnd {
            return None;
        }
        let mut p = POINT { x: 0, y: 0 };
        // SAFETY: writes the cursor position into `p`.
        unsafe { GetCursorPos(&mut p) };
        Some(self.app.map.as_ref()?.cursor((p.x - self.map_rect.left) as f64, (p.y - self.map_rect.top) as f64))
    }
}

fn lparam_xy(lparam: LPARAM) -> (i32, i32) {
    ((lparam & 0xFFFF) as i16 as i32, ((lparam >> 16) & 0xFFFF) as i16 as i32)
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // Clicks on the big map must not take the focus from SCUM.
    if msg == WM_MOUSEACTIVATE {
        return MA_NOACTIVATE as LRESULT;
    }
    // Messages sent while the overlay is busy (window creation, moves) find it
    // borrowed and get the default handling.
    let handled = OVERLAY.with(|o| {
        let Ok(mut guard) = o.try_borrow_mut() else { return None };
        let overlay = guard.as_mut()?;
        match msg {
            WM_TIMER => {
                overlay.tick();
                if overlay.app.exit {
                    // SAFETY: ends this thread's message loop.
                    unsafe { PostQuitMessage(0) };
                }
                Some(0)
            }
            WM_APP_RESTART => {
                overlay.app.handle(AppEvent::Restart);
                // SAFETY: ends this thread's message loop.
                unsafe { PostQuitMessage(0) };
                Some(0)
            }
            WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN => {
                let (x, y) = lparam_xy(lparam);
                let kind = match msg {
                    WM_MOUSEMOVE => PointerKind::Motion,
                    WM_LBUTTONDOWN => PointerKind::LeftDown,
                    WM_LBUTTONUP => PointerKind::LeftUp,
                    _ => PointerKind::RightDown,
                };
                overlay.pointer(hwnd, kind, x, y);
                Some(0)
            }
            WM_MOUSEWHEEL => {
                // Screen coordinates here; positive delta is away from the user.
                let (sx, sy) = lparam_xy(lparam);
                let delta = ((wparam >> 16) & 0xFFFF) as i16 as f64;
                let r = overlay.map_rect;
                overlay.pointer(hwnd, PointerKind::Wheel(-delta / 120.0), sx - r.left, sy - r.top);
                Some(0)
            }
            WM_MOUSELEAVE => {
                overlay.pointer(hwnd, PointerKind::Leave, 0, 0);
                Some(0)
            }
            WM_SETCURSOR => {
                let cursor = overlay.cursor(hwnd)?;
                let id = match cursor {
                    Cursor::Default => IDC_ARROW,
                    Cursor::Grab => IDC_HAND,
                    Cursor::Grabbing => IDC_SIZEALL,
                };
                // SAFETY: a system cursor.
                unsafe { SetCursor(LoadCursorW(std::ptr::null_mut(), id)) };
                Some(1)
            }
            _ => None,
        }
    });
    match handled {
        Some(result) => result,
        // SAFETY: the default handling for everything else.
        None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn register(class: &str) {
    let name = wide(class);
    // SAFETY: the class name is copied by RegisterClassExW.
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: GetModuleHandleW(std::ptr::null()),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            lpszClassName: name.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassExW(&wc);
    }
}

/// Runs the overlay; `Ok(true)` means it should be started again.
pub fn run(config: Config, events: Receiver<AppEvent>, menu_flag: Arc<AtomicBool>) -> Result<bool> {
    let app = App::new(config, menu_flag)?;
    register(MINIMAP_CLASS);
    register(MAP_CLASS);
    let (w, h) = app.renderer.dimensions();
    let minimap = Surface::create(MINIMAP_CLASS, WS_EX_TRANSPARENT, RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 })?;
    minimap.show();
    let hwnd = minimap.hwnd;
    let mut overlay = Overlay {
        app,
        events,
        minimap,
        minimap_at: (0, 0),
        map: None,
        map_rect: RECT { left: 0, top: 0, right: 0, bottom: 0 },
        pointer_inside: false,
        game_seen: false,
        last_game_check: Instant::now(),
        last_raise: Instant::now(),
    };
    let wanted = overlay.app.config.output.clone();
    overlay.place_minimap(&wanted);
    eprintln!("monitors: {}", system::monitors().iter().map(|m| m.name.clone()).collect::<Vec<_>>().join(", "));
    OVERLAY.with(|o| *o.borrow_mut() = Some(overlay));
    // SAFETY: a timer on our own window and this thread's message loop.
    unsafe {
        SetTimer(hwnd, 1, TICK.as_millis() as u32, None);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    super::wheel::set_map(None);
    let overlay = OVERLAY.with(|o| o.borrow_mut().take());
    Ok(overlay.is_some_and(|o| o.app.restart))
}

/// Whether an overlay runs already.
pub fn running() -> bool {
    let class = wide(MINIMAP_CLASS);
    // SAFETY: finds a window by class name.
    !unsafe { FindWindowW(class.as_ptr(), std::ptr::null()) }.is_null()
}

/// Asks a running overlay to restart itself (settings window button).
pub fn request_restart() -> Result<()> {
    let class = wide(MINIMAP_CLASS);
    // SAFETY: finds a window by class name and posts it a message.
    unsafe {
        let hwnd = FindWindowW(class.as_ptr(), std::ptr::null());
        if hwnd.is_null() {
            bail!("the minimap is not running");
        }
        PostMessageW(hwnd, WM_APP_RESTART, 0, 0);
    }
    Ok(())
}
