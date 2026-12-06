//! Tells typing apart from a map key press. SCUM's chat can be opened in ways
//! the T pause does not see, and search fields are clicked with the mouse, so
//! the keys around the map key decide: in a word it has letters next to it.
//! Platform-neutral: the Linux evdev watch and a future Windows keyboard hook
//! both report text keys and map key presses here.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// A text key this shortly before the map key: typing.
pub const BEFORE: Duration = Duration::from_millis(450);
/// Time to wait for a text key after the map key.
pub const AFTER: Duration = Duration::from_millis(300);

/// Milliseconds (+1, 0 = never) of the last text key other than the map key.
static LAST_TEXT: AtomicU64 = AtomicU64::new(0);

fn now() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

pub fn text_key() {
    LAST_TEXT.store(now(), Ordering::SeqCst);
}

/// The press time when no text key came just before, else None.
pub fn map_key_allowed() -> Option<u64> {
    let pressed = now();
    allowed(LAST_TEXT.load(Ordering::SeqCst), pressed).then_some(pressed)
}

/// No text key since the map key was pressed.
pub fn quiet_since(pressed: u64) -> bool {
    LAST_TEXT.load(Ordering::SeqCst) < pressed
}

pub fn allowed(last_text: u64, pressed: u64) -> bool {
    last_text == 0 || pressed.saturating_sub(last_text) >= BEFORE.as_millis() as u64
}
