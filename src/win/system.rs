//! Which window is active, which monitors exist and whether SCUM runs.

use crate::app::{AppEvent, EventSender};
use crate::config::Monitor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, MonitorFromWindow, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

const MONITORINFOF_PRIMARY: u32 = 1;

fn wide_to_string(w: &[u16]) -> String {
    let len = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..len])
}

/// A monitor's device name (`\\.\DISPLAY1`), its rectangle and whether it is the primary one.
fn monitor_info(monitor: HMONITOR) -> Option<(String, RECT, bool)> {
    // SAFETY: MONITORINFOEXW with cbSize set, as GetMonitorInfoW expects.
    unsafe {
        let mut info: MONITORINFOEXW = std::mem::zeroed();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(monitor, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO) == 0 {
            return None;
        }
        Some((wide_to_string(&info.szDevice), info.monitorInfo.rcMonitor, info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0))
    }
}

unsafe extern "system" fn collect(monitor: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
    // SAFETY: `data` is the Vec passed by `all_monitors` for this call.
    let list = unsafe { &mut *(data as *mut Vec<(String, RECT, bool)>) };
    if let Some(m) = monitor_info(monitor) {
        list.push(m);
    }
    1
}

fn all_monitors() -> Vec<(String, RECT, bool)> {
    let mut list: Vec<(String, RECT, bool)> = Vec::new();
    // SAFETY: the callback only runs during this call and gets our Vec.
    unsafe {
        EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(collect), &mut list as *mut _ as LPARAM);
    }
    list
}

/// The rectangle of the named monitor and whether it was found; the primary
/// one for "" or an unknown name.
pub fn monitor_rect(name: &str) -> (RECT, bool) {
    let list = all_monitors();
    if let Some(m) = list.iter().find(|m| !name.is_empty() && m.0.eq_ignore_ascii_case(name)) {
        return (m.1, true);
    }
    let rect = list.iter().find(|m| m.2).or(list.first()).map(|m| m.1).unwrap_or(RECT { left: 0, top: 0, right: 1920, bottom: 1080 });
    (rect, false)
}

/// The monitors for the settings window.
pub fn monitors() -> Vec<Monitor> {
    all_monitors()
        .into_iter()
        .enumerate()
        .map(|(i, (name, r, primary))| Monitor {
            name,
            description: format!("Monitor {}{}", i + 1, if primary { " (Hauptmonitor)" } else { "" }),
            width: r.right - r.left,
            height: r.bottom - r.top,
            x: r.left,
            y: r.top,
        })
        .collect()
}

/// File name of a process's program, lower case (`scum.exe`).
fn process_name(pid: u32) -> Option<String> {
    // SAFETY: the handle is closed before returning; the buffer outlives the call.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) != 0;
        CloseHandle(handle);
        if !ok {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        Some(path.rsplit('\\').next().unwrap_or(&path).to_ascii_lowercase())
    }
}

fn is_game_exe(name: &str, classes: &[String]) -> bool {
    let name = name.to_ascii_lowercase();
    classes.iter().any(|c| *c == name) || name.starts_with("scum-win64-shipping")
}

/// Running processes as (pid, lower-case exe name).
fn processes() -> Vec<(u32, String)> {
    let mut out = Vec::new();
    // SAFETY: the snapshot handle is closed at the end; the entry has dwSize set.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap as isize == -1 {
            return out;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut entry) != 0;
        while ok {
            out.push((entry.th32ProcessID, wide_to_string(&entry.szExeFile).to_ascii_lowercase()));
            ok = Process32NextW(snap, &mut entry) != 0;
        }
        CloseHandle(snap);
    }
    out
}

fn default_classes() -> Vec<String> {
    crate::config::Config::default().game_classes
}

/// The running SCUM game process (pid, exe name).
pub fn game_process() -> Option<(u32, String)> {
    let classes = default_classes();
    processes().into_iter().find(|(_, name)| is_game_exe(name, &classes))
}

/// Processes whose name contains "scum" (doctor output).
pub fn scum_like_processes() -> Vec<String> {
    let me = std::process::id();
    processes()
        .into_iter()
        .filter(|(pid, name)| *pid != me && name.contains("scum") && !name.starts_with("scum-minimap"))
        .map(|(pid, name)| format!("{pid} {name}"))
        .collect()
}

/// Reports whether SCUM is the active window, and its monitor, every 200 ms.
pub fn start_focus_watch(tx: EventSender, focused: Arc<AtomicBool>, classes: Vec<String>, verbose: bool) {
    std::thread::spawn(move || {
        let me = std::process::id();
        let mut last_window: HWND = std::ptr::null_mut();
        let mut last_output = String::new();
        loop {
            // SAFETY: plain queries about the foreground window.
            let (window, pid) = unsafe {
                let w = GetForegroundWindow();
                let mut pid = 0u32;
                GetWindowThreadProcessId(w, &mut pid);
                (w, pid)
            };
            // Our own windows (the big map) do not change anything.
            if pid != me && !window.is_null() {
                let name = process_name(pid).unwrap_or_default();
                let game = is_game_exe(&name, &classes);
                if verbose && window != last_window {
                    eprintln!("active window: {name:?} game={game}");
                }
                last_window = window;
                if game {
                    // SAFETY: MonitorFromWindow accepts any window handle.
                    let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) };
                    if let Some((output, _, _)) = monitor_info(monitor) {
                        if output != last_output {
                            last_output = output.clone();
                            let _ = tx.send(AppEvent::GameOutput(output));
                        }
                    }
                }
                if focused.swap(game, Ordering::SeqCst) != game && tx.send(AppEvent::GameFocused(game)).is_err() {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn game_names() {
        let classes = super::default_classes();
        assert!(super::is_game_exe("SCUM.exe", &classes));
        assert!(super::is_game_exe("scum-win64-shipping.exe", &classes));
        assert!(!super::is_game_exe("scum-minimap.exe", &classes));
    }
}

/// Screenshot of the named monitor (GDI; SCUM must run borderless, as for the overlay).
pub fn screenshot(name: &str) -> anyhow::Result<crate::watch::Image> {
    use windows_sys::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC, SelectObject,
        BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY,
    };
    let (rect, _) = monitor_rect(name);
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    if w <= 0 || h <= 0 {
        anyhow::bail!("monitor without size");
    }
    let mut bgra = vec![0u8; (w * h * 4) as usize];
    // SAFETY: plain GDI calls on handles created and released here; the
    // buffer holds w×h 32-bit pixels as the BITMAPINFO describes.
    let lines = unsafe {
        let screen = GetDC(std::ptr::null_mut());
        let dc = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(dc, bmp);
        let copied = BitBlt(dc, 0, 0, w, h, screen, rect.left, rect.top, SRCCOPY);
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = w;
        info.bmiHeader.biHeight = -h; // top-down
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        SelectObject(dc, old);
        let lines = if copied != 0 { GetDIBits(dc, bmp, 0, h as u32, bgra.as_mut_ptr().cast(), &mut info, DIB_RGB_COLORS) } else { 0 };
        DeleteObject(bmp);
        DeleteDC(dc);
        ReleaseDC(std::ptr::null_mut(), screen);
        lines
    };
    if lines != h {
        anyhow::bail!("screenshot failed");
    }
    for p in bgra.chunks_exact_mut(4) {
        p.swap(0, 2);
        p[3] = 255;
    }
    Ok(crate::watch::Image { width: w as u32, height: h as u32, rgba: bgra })
}
