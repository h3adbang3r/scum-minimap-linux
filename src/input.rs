//! Keyboard side: a uinput keyboard presses SCUM's "Copy Location" key, and the
//! physical keyboards are watched (read-only) for hotkeys and the chat key.

use crate::config::Config;
use crate::data::Position;
use crate::overlay::AppEvent;
use anyhow::{Context, Result};
use calloop::channel::Sender;
use evdev::{uinput::VirtualDevice, AttributeSet, EventType, InputEvent, KeyCode, RelativeAxisCode};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const VIRTUAL_NAME: &str = "scum-minimap virtual keyboard";

pub fn key(name: &str) -> Result<KeyCode> {
    let n = name.trim().to_ascii_uppercase();
    let n = if n.starts_with("KEY_") { n } else { format!("KEY_{n}") };
    KeyCode::from_str(&n).map_err(|_| anyhow::anyhow!("unknown key {name:?} (use evdev names like KEY_F11)"))
}

fn optional_key(name: &str) -> Result<Option<KeyCode>> {
    if name.trim().is_empty() { Ok(None) } else { key(name).map(Some) }
}

pub struct Shared {
    pub focused: Arc<AtomicBool>,
    pub chat: Arc<AtomicBool>,
    pub enabled: Arc<AtomicBool>,
}

/// Periodically presses the copy key while SCUM is focused and reads the clipboard.
pub fn start_copy_loop(config: &Config, shared: &Shared, tx: Sender<AppEvent>) -> Result<()> {
    let copy = key(&config.copy_key)?;
    let mut keys = AttributeSet::<KeyCode>::new();
    keys.insert(copy);
    let mut device = if config.press_key {
        match virtual_keyboard(&keys) {
            Ok(d) => Some(d),
            Err(e) => {
                eprintln!("{e:#}\nfalling back to clipboard-only mode: press Copy Location in SCUM yourself");
                let _ = tx.send(AppEvent::Error("Kein uinput: Copy-Taste selbst drücken".into()));
                None
            }
        }
    } else {
        None
    };
    let interval = Duration::from_millis(config.interval_ms.max(250));
    let (focused, chat, enabled) = (shared.focused.clone(), shared.chat.clone(), shared.enabled.clone());
    thread::spawn(move || {
        let mut last_text = String::new();
        let mut failures = 0u32;
        let mut first = true;
        loop {
            let started = Instant::now();
            if focused.load(Ordering::SeqCst) && !chat.load(Ordering::SeqCst) && enabled.load(Ordering::SeqCst) {
                if let Some(device) = device.as_mut() {
                    // Let SCUM see a held key, not a 0 ms tap.
                    let _ = device.emit(&[InputEvent::new(EventType::KEY.0, copy.code(), 1)]);
                    thread::sleep(Duration::from_millis(35));
                    let _ = device.emit(&[InputEvent::new(EventType::KEY.0, copy.code(), 0)]);
                }
                let wait = if device.is_some() { Duration::from_millis(700) } else { Duration::ZERO };
                match read_position(&last_text, wait, device.is_none()) {
                    Some((text, pos)) => {
                        last_text = text;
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
                    None if device.is_none() => {}
                    None => {
                        failures += 1;
                        if failures == 4 || failures % 30 == 0 {
                            eprintln!("position: {failures} reads in a row without a new SCUM location");
                        }
                        if failures == 4 {
                            let _ = tx.send(AppEvent::Error(format!("Keine Position: Copy Location auf {} legen?", short(copy))));
                        }
                    }
                }
            }
            thread::sleep(interval.saturating_sub(started.elapsed()));
        }
    });
    Ok(())
}

fn short(k: KeyCode) -> String {
    format!("{k:?}").trim_start_matches("KEY_").to_string()
}

/// Polls the clipboard until it holds a (preferably new) SCUM location.
fn read_position(previous: &str, timeout: Duration, only_new: bool) -> Option<(String, Position)> {
    let start = Instant::now();
    let mut same: Option<(String, Position)> = None;
    loop {
        if !timeout.is_zero() {
            thread::sleep(Duration::from_millis(60));
        }
        if let Some(text) = clipboard_text() {
            if let Some(pos) = Position::parse(&text) {
                if text != previous {
                    return Some((text, pos));
                }
                if !only_new {
                    same = Some((text, pos));
                }
            }
        }
        if start.elapsed() >= timeout {
            return same;
        }
    }
}

fn virtual_keyboard(keys: &AttributeSet<KeyCode>) -> Result<VirtualDevice> {
    VirtualDevice::builder()
        .context("cannot open /dev/uinput (see README: uinput access)")?
        .name(VIRTUAL_NAME)
        .with_keys(keys)?
        .build()
        .context("cannot create the virtual keyboard (see README: uinput access)")
}

/// Reads the clipboard as text, giving up after `CLIPBOARD_TIMEOUT`.
///
/// The text comes through a pipe from the app that owns the clipboard (SCUM via
/// XWayland). If that app never finishes writing, a plain read would block the
/// position loop forever and the minimap would freeze; this read cannot.
pub fn clipboard_text() -> Option<String> {
    use std::io::Read;
    use std::os::fd::{AsRawFd, OwnedFd};
    use wl_clipboard_rs::paste::{get_contents, ClipboardType, MimeType, Seat};
    let (pipe, _) = get_contents(ClipboardType::Regular, Seat::Unspecified, MimeType::Text).ok()?;
    let mut file = std::fs::File::from(OwnedFd::from(pipe));
    let fd = file.as_raw_fd();
    // SAFETY: fcntl/poll on a file descriptor we own for the whole block.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return None;
        }
    }
    let deadline = Instant::now() + CLIPBOARD_TIMEOUT;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                bytes.extend_from_slice(&chunk[..n]);
                if bytes.len() >= 4096 {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    let n = CLIPBOARD_STALLS.fetch_add(1, Ordering::Relaxed) + 1;
                    if n == 1 || n % 20 == 0 {
                        eprintln!("clipboard: the owner did not deliver within {} ms ({n}x so far), retrying", CLIPBOARD_TIMEOUT.as_millis());
                    }
                    return None;
                }
                let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                // SAFETY: one valid pollfd for the duration of the call.
                unsafe { libc::poll(&mut pfd, 1, left.as_millis().max(1) as i32) };
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    String::from_utf8(bytes).ok()
}

const CLIPBOARD_TIMEOUT: Duration = Duration::from_millis(400);

/// How often the clipboard owner did not deliver in time.
pub static CLIPBOARD_STALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Watches all physical keyboards for hotkeys. Needs read access to /dev/input/event*.
pub fn start_keyboard_watch(config: &Config, shared: &Shared, tx: Sender<AppEvent>) -> Result<usize> {
    let toggle = optional_key(&config.toggle_key)?;
    let zoom_in = optional_key(&config.zoom_in_key)?;
    let zoom_out = optional_key(&config.zoom_out_key)?;
    let map = optional_key(&config.map_key)?;
    let chat_open: Vec<KeyCode> = config.chat_keys.iter().map(|k| key(k)).collect::<Result<_>>()?;
    let mut count = 0;
    for (path, mut device) in evdev::enumerate() {
        let is_keyboard = device.supported_keys().is_some_and(|k| k.contains(KeyCode::KEY_A) && k.contains(KeyCode::KEY_ENTER));
        if !is_keyboard || device.name().is_some_and(|n| n == VIRTUAL_NAME) {
            continue;
        }
        count += 1;
        eprintln!("keyboard: {} ({})", device.name().unwrap_or("?"), path.display());
        let (tx, chat, focused, enabled) = (tx.clone(), shared.chat.clone(), shared.focused.clone(), shared.enabled.clone());
        let chat_open = chat_open.clone();
        thread::spawn(move || {
            let mut chat_since = Instant::now();
            loop {
                let Ok(events) = device.fetch_events() else { return };
                for ev in events {
                    if ev.event_type() != EventType::KEY || ev.value() != 1 {
                        continue;
                    }
                    let k = KeyCode(ev.code());
                    let in_game = focused.load(Ordering::SeqCst);
                    if chat.load(Ordering::SeqCst) {
                        let close = matches!(k, KeyCode::KEY_ENTER | KeyCode::KEY_KPENTER | KeyCode::KEY_ESC)
                            || chat_since.elapsed() > Duration::from_secs(120);
                        if close {
                            chat.store(false, Ordering::SeqCst);
                            let _ = tx.send(AppEvent::ChatPaused(false));
                        }
                        continue;
                    }
                    if !in_game {
                        continue;
                    }
                    if chat_open.contains(&k) {
                        chat.store(true, Ordering::SeqCst);
                        chat_since = Instant::now();
                        let _ = tx.send(AppEvent::ChatPaused(true));
                    } else if Some(k) == toggle {
                        let now = !enabled.load(Ordering::SeqCst);
                        enabled.store(now, Ordering::SeqCst);
                        let _ = tx.send(AppEvent::Toggle);
                    } else if Some(k) == map {
                        let _ = tx.send(AppEvent::ToggleMap);
                    } else if k == KeyCode::KEY_ESC {
                        let _ = tx.send(AppEvent::CloseMap);
                    } else if Some(k) == zoom_in {
                        let _ = tx.send(AppEvent::Zoom(1));
                    } else if Some(k) == zoom_out {
                        let _ = tx.send(AppEvent::Zoom(-1));
                    }
                }
            }
        });
    }
    Ok(count)
}

/// Watches mice (read-only) for wheel turns. KWin does not hand wheel events
/// to the small SCUM-map hint while SCUM's map is open, so they are read here.
pub fn start_wheel_watch(tx: Sender<AppEvent>) -> usize {
    let mut count = 0;
    for (path, mut device) in evdev::enumerate() {
        if !device.supported_relative_axes().is_some_and(|r| r.contains(RelativeAxisCode::REL_WHEEL)) {
            continue;
        }
        count += 1;
        eprintln!("wheel: {} ({})", device.name().unwrap_or("?"), path.display());
        let tx = tx.clone();
        thread::spawn(move || loop {
            let Ok(events) = device.fetch_events() else { return };
            for ev in events {
                if ev.event_type() == EventType::RELATIVE && ev.code() == RelativeAxisCode::REL_WHEEL.0 && ev.value() != 0 {
                    if tx.send(AppEvent::Wheel).is_err() {
                        return;
                    }
                }
            }
        });
    }
    count
}

#[cfg(test)]
mod tests {
    #[test]
    fn key_names() {
        assert_eq!(super::key("F11").unwrap(), evdev::KeyCode::KEY_F11);
        assert_eq!(super::key("KEY_KPPLUS").unwrap(), evdev::KeyCode::KEY_KPPLUS);
        assert!(super::key("NOPE").is_err());
    }
}
