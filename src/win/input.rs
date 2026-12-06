//! Keyboard and clipboard on Windows: SendInput presses SCUM's "Copy
//! Location" key, the Win32 clipboard delivers the location, and a low-level
//! keyboard hook watches (never swallows) the hotkeys and the chat key.

use super::keys;
use crate::app::{AppEvent, EventSender, Shared};
use crate::config::Config;
use crate::data::Position;
use crate::typing;
use anyhow::Result;
use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HGLOBAL, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, GetClipboardSequenceNumber, OpenClipboard};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    KEYEVENTF_SCANCODE, MAPVK_VK_TO_VSC, VK_ESCAPE, VK_RETURN,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, SetWindowsHookExW, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, WH_KEYBOARD_LL, WM_KEYDOWN,
    WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

/// Reads the clipboard as text (`None`: empty, not text, or busy).
pub fn clipboard_text() -> Option<String> {
    // SAFETY: the clipboard is opened, read and closed in this block; the
    // global memory is only touched between GlobalLock and GlobalUnlock.
    unsafe {
        let mut opened = false;
        for _ in 0..10 {
            if OpenClipboard(std::ptr::null_mut()) != 0 {
                opened = true;
                break;
            }
            // SCUM may be writing right now.
            thread::sleep(Duration::from_millis(10));
        }
        if !opened {
            return None;
        }
        let handle = GetClipboardData(CF_UNICODETEXT as u32) as HGLOBAL;
        let mut text = None;
        if !handle.is_null() {
            let ptr = GlobalLock(handle) as *const u16;
            if !ptr.is_null() {
                let max = (GlobalSize(handle) / 2).min(8192);
                let slice = std::slice::from_raw_parts(ptr, max);
                let len = slice.iter().position(|&c| c == 0).unwrap_or(max);
                text = Some(String::from_utf16_lossy(&slice[..len]));
                GlobalUnlock(handle);
            }
        }
        CloseClipboard();
        text
    }
}

fn sequence() -> u32 {
    // SAFETY: no arguments, no state.
    unsafe { GetClipboardSequenceNumber() }
}

/// Presses and releases a key by its scan code, as a real keyboard would.
fn press(vk: u16) {
    // SAFETY: plain value conversions and one SendInput call with a valid array.
    unsafe {
        let scan = MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) as u16;
        let ext = if keys::extended(vk) { KEYEVENTF_EXTENDEDKEY } else { 0 };
        let input = |up: bool| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: scan,
                    dwFlags: KEYEVENTF_SCANCODE | ext | if up { KEYEVENTF_KEYUP } else { 0 },
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        SendInput(1, &input(false), std::mem::size_of::<INPUT>() as i32);
        // Let SCUM see a held key, not a 0 ms tap.
        thread::sleep(Duration::from_millis(35));
        SendInput(1, &input(true), std::mem::size_of::<INPUT>() as i32);
    }
}

/// Periodically presses the copy key while SCUM is focused and reads the clipboard.
pub fn start_copy_loop(config: &Config, shared: &Shared, tx: EventSender) -> Result<()> {
    let copy = keys::required(&config.copy_key)?;
    let press_key = config.press_key;
    let interval = Duration::from_millis(config.interval_ms.max(250));
    let label = crate::settings::key_label(&config.copy_key);
    let shared = shared.clone();
    thread::spawn(move || {
        let mut failures = 0u32;
        let mut first = true;
        let mut last_seq = sequence();
        loop {
            let started = Instant::now();
            let active = shared.focused.load(Ordering::SeqCst)
                && !shared.chat.load(Ordering::SeqCst)
                && shared.enabled.load(Ordering::SeqCst)
                && !shared.menu.load(Ordering::SeqCst);
            if active {
                if press_key {
                    press(copy);
                }
                // SCUM writes the location even when it did not change, so a
                // new clipboard sequence number means SCUM answered.
                let wait = if press_key { Duration::from_millis(700) } else { Duration::ZERO };
                let mut found = None;
                loop {
                    let seq = sequence();
                    if seq != last_seq {
                        last_seq = seq;
                        if let Some(pos) = clipboard_text().as_deref().and_then(Position::parse) {
                            found = Some(pos);
                            break;
                        }
                    }
                    if started.elapsed() >= wait {
                        break;
                    }
                    thread::sleep(Duration::from_millis(30));
                }
                match found {
                    Some(pos) => {
                        if failures >= 4 {
                            eprintln!("position: back after {failures} failed reads");
                        } else if first {
                            eprintln!("position: first one received");
                        }
                        first = false;
                        failures = 0;
                        if tx.send(AppEvent::Position(pos)).is_err() {
                            return;
                        }
                    }
                    None if !press_key => {}
                    None => {
                        failures += 1;
                        if failures == 4 || failures % 30 == 0 {
                            eprintln!("position: {failures} presses of {label} without a SCUM location in the clipboard");
                        }
                        if failures == 4 {
                            let _ = tx.send(AppEvent::Error(format!("Keine Position: Copy Location auf {label} legen?")));
                        }
                    }
                }
            }
            thread::sleep(interval.saturating_sub(started.elapsed()));
        }
    });
    Ok(())
}

/// What the hook needs, kept in its thread.
struct Hotkeys {
    tx: EventSender,
    shared: Shared,
    toggle: Option<u16>,
    zoom_in: Option<u16>,
    zoom_out: Option<u16>,
    map: Option<u16>,
    /// Ignore the map key while typing (a letter right before or after it).
    guard_map: bool,
    chat_open: Vec<u16>,
    chat_since: Instant,
    /// Keys held down, so auto-repeat counts once.
    down: HashSet<u32>,
}

thread_local! {
    static HOTKEYS: RefCell<Option<Hotkeys>> = const { RefCell::new(None) };
}

impl Hotkeys {
    fn key_down(&mut self, vk: u16) {
        if keys::is_text_key(vk) && Some(vk) != self.map {
            typing::text_key();
        }
        let shared = &self.shared;
        // Main menu (minimap hidden there): typing a server name is no hotkey.
        let in_game = shared.focused.load(Ordering::SeqCst) && !shared.menu.load(Ordering::SeqCst);
        if shared.chat.load(Ordering::SeqCst) {
            let close = vk == VK_RETURN || vk == VK_ESCAPE || self.chat_since.elapsed() > Duration::from_secs(120);
            if close {
                shared.chat.store(false, Ordering::SeqCst);
                let _ = self.tx.send(AppEvent::ChatPaused(false));
            }
            return;
        }
        if !in_game {
            return;
        }
        let k = Some(vk);
        if self.chat_open.contains(&vk) {
            shared.chat.store(true, Ordering::SeqCst);
            self.chat_since = Instant::now();
            let _ = self.tx.send(AppEvent::ChatPaused(true));
        } else if k == self.toggle {
            let now = !shared.enabled.load(Ordering::SeqCst);
            shared.enabled.store(now, Ordering::SeqCst);
            let _ = self.tx.send(AppEvent::Toggle);
        } else if k == self.map {
            if !self.guard_map {
                let _ = self.tx.send(AppEvent::ToggleMap);
            } else if let Some(pressed) = typing::map_key_allowed() {
                // Wait a moment: a letter right after it means a word is being typed.
                let tx = self.tx.clone();
                thread::spawn(move || {
                    thread::sleep(typing::AFTER);
                    if typing::quiet_since(pressed) {
                        let _ = tx.send(AppEvent::ToggleMap);
                    } else {
                        eprintln!("map key: ignored, a letter followed (typing)");
                    }
                });
            } else {
                eprintln!("map key: ignored, a letter came just before (typing)");
            }
        } else if vk == VK_ESCAPE {
            let _ = self.tx.send(AppEvent::CloseMap);
        } else if k == self.zoom_in {
            let _ = self.tx.send(AppEvent::Zoom(1));
        } else if k == self.zoom_out {
            let _ = self.tx.send(AppEvent::Zoom(-1));
        }
    }
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        // SAFETY: for WH_KEYBOARD_LL, lparam points to a KBDLLHOOKSTRUCT.
        let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        // Our own Copy Location presses are no hotkeys.
        if info.flags & LLKHF_INJECTED == 0 {
            let msg = wparam as u32;
            HOTKEYS.with(|h| {
                let Ok(mut h) = h.try_borrow_mut() else { return };
                let Some(h) = h.as_mut() else { return };
                if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
                    if h.down.insert(info.vkCode) {
                        h.key_down(info.vkCode as u16);
                    }
                } else if msg == WM_KEYUP || msg == WM_SYSKEYUP {
                    h.down.remove(&info.vkCode);
                }
            });
        }
    }
    // Never swallow a key: SCUM gets every one.
    // SAFETY: passing the hook arguments on unchanged.
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

/// Watches the keyboard for hotkeys with a low-level hook in its own thread.
pub fn start_keyboard_hook(config: &Config, shared: &Shared, tx: EventSender) -> Result<()> {
    let hotkeys = Hotkeys {
        tx,
        shared: shared.clone(),
        toggle: keys::optional(&config.toggle_key)?,
        zoom_in: keys::optional(&config.zoom_in_key)?,
        zoom_out: keys::optional(&config.zoom_out_key)?,
        map: keys::optional(&config.map_key)?,
        guard_map: config.map_typing_guard && keys::optional(&config.map_key)?.is_some_and(keys::is_text_key),
        chat_open: config.chat_keys.iter().map(|k| keys::required(k)).collect::<Result<_>>()?,
        chat_since: Instant::now(),
        down: HashSet::new(),
    };
    thread::spawn(move || {
        HOTKEYS.with(|h| *h.borrow_mut() = Some(hotkeys));
        // SAFETY: the hook procedure lives for the whole program; the message
        // loop below keeps it running in this thread.
        unsafe {
            let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), GetModuleHandleW(std::ptr::null()), 0);
            if hook.is_null() {
                eprintln!("hotkeys disabled: cannot install the keyboard hook");
                return;
            }
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {}
        }
    });
    Ok(())
}
