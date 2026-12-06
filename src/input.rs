//! Keyboard side: a uinput keyboard presses SCUM's "Copy Location" key, and the
//! physical keyboards are watched (read-only) for hotkeys and the chat key.

use crate::config::Config;
use crate::data::Position;
use crate::overlay::AppEvent;
use crate::typing;
use anyhow::{Context, Result};
use calloop::channel::Sender;
use evdev::{uinput::VirtualDevice, AttributeSet, EventType, InputEvent, KeyCode, RelativeAxisCode};
use std::collections::VecDeque;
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
    /// SCUM sits in its main menu and the minimap is hidden there: no key presses.
    pub menu: Arc<AtomicBool>,
}

/// Periodically presses the copy key while SCUM is focused and reads the clipboard.
pub fn start_copy_loop(config: &Config, shared: &Shared, tx: Sender<AppEvent>) -> Result<()> {
    let copy = key(&config.copy_key)?;
    let mut keys = AttributeSet::<KeyCode>::new();
    keys.insert(copy);
    let mut device = if config.press_key {
        let uinput = match virtual_keyboard(&keys) {
            Ok(d) => Some(d),
            Err(e) => {
                eprintln!("{e:#}");
                None
            }
        };
        let xtest = XTestKey::connect(copy);
        if xtest.is_none() && uinput.is_none() {
            eprintln!("falling back to clipboard-only mode: press Copy Location in SCUM yourself");
            let _ = tx.send(AppEvent::Error("Kein uinput: Copy-Taste selbst drücken".into()));
            None
        } else {
            Some(Presser::new(xtest, uinput, copy))
        }
    } else {
        None
    };
    let interval = Duration::from_millis(config.interval_ms.max(250));
    let (focused, chat, enabled) = (shared.focused.clone(), shared.chat.clone(), shared.enabled.clone());
    let menu = shared.menu.clone();
    thread::spawn(move || {
        let mut clipboard = Clipboard::new();
        // The last few location texts. SCUM can stop updating its clipboard
        // while the X11 side and KWin's Wayland copy hold two different old
        // locations; reading them in turn looked like a fresh position every
        // time and the minimap stood still with no failure counted. A text
        // seen recently is therefore not new.
        let mut recent: VecDeque<String> = VecDeque::new();
        let mut log = ReadLog::new();
        let mut failures = 0u32;
        // Reads in a row that returned the very same text. A player standing
        // still does that, but so does SCUM when it stops refreshing its
        // clipboard (the freeze): the text stays put while the player runs.
        // The two look identical, so after a few such reads SCUM is nudged
        // anyway, less and less often while the text stays the same.
        let mut unchanged = 0u32;
        let mut first = true;
        loop {
            let started = Instant::now();
            if focused.load(Ordering::SeqCst)
                && !chat.load(Ordering::SeqCst)
                && enabled.load(Ordering::SeqCst)
                && !menu.load(Ordering::SeqCst)
            {
                if let Some(device) = device.as_mut() {
                    device.press();
                }
                let wait = if device.is_some() { Duration::from_millis(700) } else { Duration::ZERO };
                let previous = recent.back().cloned().unwrap_or_default();
                let result = match read_position(&mut clipboard, &recent, &previous, wait) {
                    Read::New(text, pos) => {
                        if unchanged >= 3 {
                            eprintln!("position: moving again after {unchanged} unchanged reads");
                        }
                        unchanged = 0;
                        log.new_position(clipboard.source, &pos);
                        Some((text, pos))
                    }
                    // Unchanged: the player stands still, which still counts as
                    // SCUM answering the key. An older location again does not.
                    Read::Old(text) if text == previous => {
                        log.same += 1;
                        unchanged += 1;
                        if device.is_some() && nudge_due(unchanged) {
                            eprintln!("position: the same SCUM location {unchanged} reads in a row");
                            let _ = tx.send(AppEvent::Stuck);
                        }
                        match device.is_some() {
                            true => Position::parse(&text).map(|pos| (text, pos)),
                            false => None,
                        }
                    }
                    Read::Old(_) => {
                        log.repeats += 1;
                        None
                    }
                    Read::Nothing => {
                        log.nothing += 1;
                        None
                    }
                };
                match result {
                    Some((text, pos)) => {
                        if recent.back() != Some(&text) {
                            recent.retain(|t| *t != text);
                            recent.push_back(text);
                            if recent.len() > RECENT {
                                recent.pop_front();
                            }
                        }
                        if failures >= 4 {
                            eprintln!("position: back after {failures} failed reads");
                        } else if first {
                            eprintln!("position: first one received");
                        }
                        first = false;
                        failures = 0;
                        if let Some(device) = device.as_mut() {
                            device.worked();
                        }
                        if tx.send(AppEvent::Position(pos)).is_err() {
                            return;
                        }
                    }
                    None if device.is_none() => {}
                    None => {
                        failures += 1;
                        if let Some(device) = device.as_mut() {
                            device.failed();
                        }
                        if failures == 4 || failures % 30 == 0 {
                            eprintln!(
                                "position: {failures} reads in a row without a new SCUM location (X11: {}; Wayland: {})",
                                clipboard.x11_seen, clipboard.wayland_seen
                            );
                        }
                        if failures == 3 || (failures > 3 && failures % 5 == 0) {
                            let _ = tx.send(AppEvent::Stuck);
                        }
                        if failures == 4 {
                            let _ = tx.send(AppEvent::Error(format!("Keine Position: Copy Location auf {} legen?", short(copy))));
                        }
                    }
                }
            }
            log.flush(focused.load(Ordering::SeqCst));
            thread::sleep(interval.saturating_sub(started.elapsed()));
        }
    });
    Ok(())
}

/// Presses SCUM's Copy Location key. Preferred: XTest straight into XWayland,
/// which hands the key to SCUM like a real one; the uinput keyboard goes
/// through KWin and SCUM ignored it for minutes at a time. After three misses
/// in a row the other way is tried, so whichever works wins.
struct Presser {
    xtest: Option<XTestKey>,
    uinput: Option<VirtualDevice>,
    key: KeyCode,
    use_xtest: bool,
    misses: u32,
    announced: bool,
}

impl Presser {
    fn new(xtest: Option<XTestKey>, uinput: Option<VirtualDevice>, key: KeyCode) -> Presser {
        let use_xtest = xtest.is_some();
        Presser { xtest, uinput, key, use_xtest, misses: 0, announced: false }
    }

    fn method(&self) -> &'static str {
        if self.use_xtest { "XTest (XWayland)" } else { "uinput" }
    }

    fn press(&mut self) {
        if !self.announced {
            eprintln!("copy key: pressing {} via {}", short(self.key), self.method());
            self.announced = true;
        }
        if self.use_xtest {
            if let Some(x) = self.xtest.as_mut() {
                if x.press().is_ok() {
                    return;
                }
                eprintln!("copy key: XTest failed, using uinput");
                self.xtest = None;
                self.use_xtest = false;
            }
        }
        if let Some(device) = self.uinput.as_mut() {
            // Let SCUM see a held key, not a 0 ms tap.
            let _ = device.emit(&[InputEvent::new(EventType::KEY.0, self.key.code(), 1)]);
            thread::sleep(Duration::from_millis(35));
            let _ = device.emit(&[InputEvent::new(EventType::KEY.0, self.key.code(), 0)]);
        }
    }

    fn worked(&mut self) {
        self.misses = 0;
    }

    fn failed(&mut self) {
        self.misses += 1;
        let other = if self.use_xtest { self.uinput.is_some() } else { self.xtest.is_some() };
        if self.misses >= 3 && other {
            self.use_xtest = !self.use_xtest;
            self.misses = 0;
            eprintln!("copy key: no location after 3 presses, switching to {}", self.method());
        }
    }
}

/// Fake key presses through the X server's XTEST extension.
struct XTestKey {
    conn: x11rb::rust_connection::RustConnection,
    keycode: u8,
}

impl XTestKey {
    fn connect(key: KeyCode) -> Option<XTestKey> {
        use x11rb::protocol::xtest::ConnectionExt;
        std::env::var_os("DISPLAY")?;
        let (conn, _) = x11rb::connect(None).ok()?;
        conn.xtest_get_version(2, 2).ok()?.reply().ok()?;
        // XWayland numbers keys like evdev, shifted by 8.
        let keycode = u8::try_from(key.code() + 8).ok()?;
        Some(XTestKey { conn, keycode })
    }

    fn press(&mut self) -> Result<(), String> {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{ConnectionExt as _, KEY_PRESS_EVENT, KEY_RELEASE_EVENT};
        use x11rb::protocol::xtest::ConnectionExt;
        let fake = |kind: u8| {
            self.conn.xtest_fake_input(kind, self.keycode, 0, x11rb::NONE, 0, 0, 0).map_err(|e| e.to_string())?;
            self.conn.flush().map_err(|e| e.to_string())
        };
        fake(KEY_PRESS_EVENT)?;
        thread::sleep(Duration::from_millis(35));
        fake(KEY_RELEASE_EVENT)?;
        // Round trip, so a dead connection shows up as an error here.
        self.conn.get_input_focus().map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
        Ok(())
    }
}

fn short(k: KeyCode) -> String {
    format!("{k:?}").trim_start_matches("KEY_").to_string()
}

/// Where SCUM's location is read from. SCUM runs under XWayland, so its own
/// X11 clipboard comes first; KWin's copy of it on the Wayland side can lag
/// behind or stay stale until something else on the desktop changes (which is
/// why the minimap froze until the big map was opened).
pub struct Clipboard {
    x11: Option<X11Clipboard>,
    x11_tried: Option<Instant>,
    /// What the last read found, for the log.
    pub x11_seen: String,
    pub wayland_seen: String,
    /// Where the last location came from: "X11" or "Wayland".
    pub source: &'static str,
    announced: bool,
}

impl Clipboard {
    pub fn new() -> Clipboard {
        Clipboard { x11: None, x11_tried: None, x11_seen: "-".into(), wayland_seen: "-".into(), source: "-", announced: false }
    }

    /// Text that holds a SCUM location, X11 first, then Wayland.
    pub fn location_text(&mut self) -> Option<String> {
        if self.x11.is_none() && self.x11_tried.is_none_or(|t| t.elapsed() > Duration::from_secs(30)) {
            self.x11_tried = Some(Instant::now());
            self.x11 = X11Clipboard::connect();
            if self.x11.is_none() {
                self.x11_seen = "no X11 connection".into();
            }
        }
        if let Some(x) = self.x11.as_mut() {
            match x.read(CLIPBOARD_TIMEOUT) {
                Ok(X11Read::Text(text)) => {
                    self.x11_seen = describe(&text);
                    if Position::parse(&text).is_some() {
                        if !self.announced {
                            eprintln!("clipboard: reading SCUM's location from its X11 clipboard");
                            self.announced = true;
                        }
                        self.source = "X11";
                        return Some(text);
                    }
                }
                Ok(X11Read::Empty) => self.x11_seen = "empty".into(),
                Ok(X11Read::NoAnswer) => self.x11_seen = format!("owner did not answer within {} ms", CLIPBOARD_TIMEOUT.as_millis()),
                Err(e) => {
                    self.x11_seen = format!("error: {e}");
                    self.x11 = None;
                }
            }
        }
        let text = clipboard_text();
        self.wayland_seen = match &text {
            Some(t) => describe(t),
            None => "empty or not readable".into(),
        };
        self.source = "Wayland";
        text
    }
}

fn describe(text: &str) -> String {
    if Position::parse(text).is_some() {
        return "SCUM location".into();
    }
    let short: String = text.chars().take(24).collect();
    format!("{} chars, not a location ({short:?}…)", text.chars().count())
}

enum X11Read {
    Text(String),
    Empty,
    NoAnswer,
}

/// Reads the X11 CLIPBOARD selection through a tiny input-only window.
struct X11Clipboard {
    conn: x11rb::rust_connection::RustConnection,
    window: u32,
    clipboard: u32,
    utf8: u32,
    property: u32,
}

impl X11Clipboard {
    fn connect() -> Option<X11Clipboard> {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{ConnectionExt, CreateWindowAux, WindowClass};
        std::env::var_os("DISPLAY")?;
        let (conn, screen) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots.get(screen)?.root;
        let window = conn.generate_id().ok()?;
        conn.create_window(0, window, root, 0, 0, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &CreateWindowAux::new()).ok()?;
        let atom = |name: &[u8]| conn.intern_atom(false, name).ok()?.reply().ok().map(|r| r.atom);
        let (clipboard, utf8, property) = (atom(b"CLIPBOARD")?, atom(b"UTF8_STRING")?, atom(b"SCUM_MINIMAP_CLIP")?);
        conn.flush().ok()?;
        Some(X11Clipboard { conn, window, clipboard, utf8, property })
    }

    fn read(&mut self, timeout: Duration) -> Result<X11Read, String> {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{AtomEnum, ConnectionExt};
        use x11rb::protocol::Event;
        let owner = self.conn.get_selection_owner(self.clipboard).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?.owner;
        if owner == x11rb::NONE {
            return Ok(X11Read::Empty);
        }
        // Answers to earlier requests that came too late.
        while let Ok(Some(_)) = self.conn.poll_for_event() {}
        self.conn
            .convert_selection(self.window, self.clipboard, self.utf8, self.property, x11rb::CURRENT_TIME)
            .map_err(|e| e.to_string())?;
        self.conn.flush().map_err(|e| e.to_string())?;
        let deadline = Instant::now() + timeout;
        loop {
            match self.conn.poll_for_event().map_err(|e| e.to_string())? {
                Some(Event::SelectionNotify(e)) if e.requestor == self.window => {
                    if e.property == x11rb::NONE {
                        return Ok(X11Read::Empty);
                    }
                    let reply = self
                        .conn
                        .get_property(true, self.window, self.property, AtomEnum::ANY, 0, 1024)
                        .map_err(|e| e.to_string())?
                        .reply()
                        .map_err(|e| e.to_string())?;
                    return Ok(String::from_utf8(reply.value).map_or(X11Read::Empty, X11Read::Text));
                }
                Some(_) => {}
                None if Instant::now() >= deadline => return Ok(X11Read::NoAnswer),
                None => thread::sleep(Duration::from_millis(5)),
            }
        }
    }
}

/// Polls the clipboard until it holds a (preferably new) SCUM location.
/// Whether the `unchanged`-th identical read in a row should nudge SCUM:
/// after 3, 8, 18 and 38 reads, then every 30 (about every 30 s), so a player
/// who really stands still is bothered rarely.
fn nudge_due(unchanged: u32) -> bool {
    matches!(unchanged, 3 | 8 | 18 | 38) || (unchanged > 38 && (unchanged - 38) % 30 == 0)
}

/// How many recent location texts count as "not new".
const RECENT: usize = 8;

enum Read {
    /// A location not among the recent ones.
    New(String, Position),
    /// A location seen recently (unchanged, or an older one again).
    Old(String),
    Nothing,
}

/// Waits up to `timeout` for a location that is not among `recent`; failing
/// that, reports the unchanged one (`previous`) over an older one.
fn read_position(clipboard: &mut Clipboard, recent: &VecDeque<String>, previous: &str, timeout: Duration) -> Read {
    let start = Instant::now();
    let mut result = Read::Nothing;
    loop {
        if !timeout.is_zero() {
            thread::sleep(Duration::from_millis(60));
        }
        if let Some(text) = clipboard.location_text() {
            if let Some(pos) = Position::parse(&text) {
                if !recent.contains(&text) {
                    return Read::New(text, pos);
                }
                if text == previous || !matches!(&result, Read::Old(t) if t == previous) {
                    result = Read::Old(text);
                }
            }
        }
        if start.elapsed() >= timeout {
            return result;
        }
    }
}

/// Every 10 s while SCUM is active: where the locations came from and
/// whether they actually moved, so a standing minimap can be told apart
/// from a standing player.
struct ReadLog {
    since: Instant,
    x11: u32,
    wayland: u32,
    same: u32,
    repeats: u32,
    nothing: u32,
    first: Option<Position>,
    last: Option<Position>,
}

impl ReadLog {
    fn new() -> ReadLog {
        ReadLog { since: Instant::now(), x11: 0, wayland: 0, same: 0, repeats: 0, nothing: 0, first: None, last: None }
    }

    fn new_position(&mut self, source: &str, pos: &Position) {
        if source == "X11" {
            self.x11 += 1;
        } else {
            self.wayland += 1;
        }
        if self.first.is_none() {
            self.first = Some(*pos);
        }
        self.last = Some(*pos);
    }

    fn flush(&mut self, focused: bool) {
        if self.since.elapsed() < Duration::from_secs(10) {
            return;
        }
        if focused {
            let moved = match (&self.first, &self.last) {
                (Some(a), Some(b)) => format!("{:.0} m", ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt() / 100.0),
                _ => "-".into(),
            };
            let at = self.last.map(|p| format!("X={:.0} Y={:.0}", p.x, p.y)).unwrap_or_else(|| "-".into());
            eprintln!(
                "clipboard 10 s: {} new from X11, {} from Wayland, {} unchanged, {} older ones again, {} without a location; moved {moved}, now {at}",
                self.x11, self.wayland, self.same, self.repeats, self.nothing
            );
        }
        *self = ReadLog::new();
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
    let guard_map = config.map_typing_guard && map.is_some_and(is_text_key);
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
        let menu = shared.menu.clone();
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
                    if is_text_key(k) && Some(k) != map {
                        typing::text_key();
                    }
                    // Main menu (minimap hidden there): typing a server name is no hotkey.
                    let in_game = focused.load(Ordering::SeqCst) && !menu.load(Ordering::SeqCst);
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
                        if !guard_map {
                            let _ = tx.send(AppEvent::ToggleMap);
                        } else if let Some(pressed) = typing::map_key_allowed() {
                            // Wait a moment: a letter right after it means a word is being typed.
                            let tx = tx.clone();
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

/// Keys that put text into a chat or search field.
fn is_text_key(k: KeyCode) -> bool {
    use KeyCode as K;
    let letters = [
        K::KEY_A, K::KEY_B, K::KEY_C, K::KEY_D, K::KEY_E, K::KEY_F, K::KEY_G, K::KEY_H, K::KEY_I, K::KEY_J, K::KEY_K,
        K::KEY_L, K::KEY_M, K::KEY_N, K::KEY_O, K::KEY_P, K::KEY_Q, K::KEY_R, K::KEY_S, K::KEY_T, K::KEY_U, K::KEY_V,
        K::KEY_W, K::KEY_X, K::KEY_Y, K::KEY_Z,
    ];
    let others = [
        K::KEY_1, K::KEY_2, K::KEY_3, K::KEY_4, K::KEY_5, K::KEY_6, K::KEY_7, K::KEY_8, K::KEY_9, K::KEY_0,
        K::KEY_SPACE, K::KEY_BACKSPACE, K::KEY_MINUS, K::KEY_EQUAL, K::KEY_LEFTBRACE, K::KEY_RIGHTBRACE,
        K::KEY_SEMICOLON, K::KEY_APOSTROPHE, K::KEY_GRAVE, K::KEY_BACKSLASH, K::KEY_COMMA, K::KEY_DOT, K::KEY_SLASH,
        K::KEY_102ND,
    ];
    letters.contains(&k) || others.contains(&k)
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

    #[test]
    fn text_keys() {
        use evdev::KeyCode as K;
        assert!(super::is_text_key(K::KEY_M) && super::is_text_key(K::KEY_SPACE) && super::is_text_key(K::KEY_7));
        assert!(!super::is_text_key(K::KEY_F10) && !super::is_text_key(K::KEY_ENTER) && !super::is_text_key(K::KEY_LEFTSHIFT));
    }

    #[test]
    fn typing_guard() {
        use crate::typing::allowed;
        assert!(allowed(0, 5));
        assert!(!allowed(1000, 1200));
        assert!(allowed(1000, 1500));
    }
}
