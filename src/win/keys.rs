//! The config names keys like Linux evdev does (KEY_F11, KEY_KPPLUS…), so one
//! config.toml and one settings window serve both systems. Here those names
//! become Windows virtual-key codes.

use windows_sys::Win32::UI::Input::KeyboardAndMouse as km;

/// Virtual-key code for an evdev key name (with or without `KEY_`).
pub fn vk(name: &str) -> Option<u16> {
    let n = name.trim().to_ascii_uppercase();
    let n = n.strip_prefix("KEY_").unwrap_or(&n);
    if let Some(f) = n.strip_prefix('F').and_then(|d| d.parse::<u16>().ok()) {
        return (1..=24).contains(&f).then_some(km::VK_F1 + f - 1);
    }
    if n.len() == 1 {
        let c = n.as_bytes()[0];
        if c.is_ascii_uppercase() || c.is_ascii_digit() {
            return Some(c as u16);
        }
    }
    if let Some(d) = n.strip_prefix("KP").and_then(|d| d.parse::<u16>().ok()) {
        return (d <= 9).then_some(km::VK_NUMPAD0 + d);
    }
    Some(match n {
        "KPPLUS" => km::VK_ADD,
        "KPMINUS" => km::VK_SUBTRACT,
        "KPASTERISK" => km::VK_MULTIPLY,
        "KPSLASH" => km::VK_DIVIDE,
        "KPDOT" => km::VK_DECIMAL,
        "KPENTER" | "ENTER" => km::VK_RETURN,
        "ESC" => km::VK_ESCAPE,
        "SPACE" => km::VK_SPACE,
        "TAB" => km::VK_TAB,
        "BACKSPACE" => km::VK_BACK,
        "INSERT" => km::VK_INSERT,
        "DELETE" => km::VK_DELETE,
        "HOME" => km::VK_HOME,
        "END" => km::VK_END,
        "PAGEUP" => km::VK_PRIOR,
        "PAGEDOWN" => km::VK_NEXT,
        "UP" => km::VK_UP,
        "DOWN" => km::VK_DOWN,
        "LEFT" => km::VK_LEFT,
        "RIGHT" => km::VK_RIGHT,
        "PAUSE" => km::VK_PAUSE,
        "SCROLLLOCK" => km::VK_SCROLL,
        "NUMLOCK" => km::VK_NUMLOCK,
        "CAPSLOCK" => km::VK_CAPITAL,
        "SYSRQ" => km::VK_SNAPSHOT,
        "MINUS" => km::VK_OEM_MINUS,
        "EQUAL" => km::VK_OEM_PLUS,
        "COMMA" => km::VK_OEM_COMMA,
        "DOT" => km::VK_OEM_PERIOD,
        "SEMICOLON" => km::VK_OEM_1,
        "SLASH" => km::VK_OEM_2,
        "GRAVE" => km::VK_OEM_3,
        "LEFTBRACE" => km::VK_OEM_4,
        "BACKSLASH" => km::VK_OEM_5,
        "RIGHTBRACE" => km::VK_OEM_6,
        "APOSTROPHE" => km::VK_OEM_7,
        "102ND" => km::VK_OEM_102,
        "LEFTSHIFT" => km::VK_LSHIFT,
        "RIGHTSHIFT" => km::VK_RSHIFT,
        "LEFTCTRL" => km::VK_LCONTROL,
        "RIGHTCTRL" => km::VK_RCONTROL,
        "LEFTALT" => km::VK_LMENU,
        "RIGHTALT" => km::VK_RMENU,
        _ => return None,
    })
}

pub fn required(name: &str) -> anyhow::Result<u16> {
    vk(name).ok_or_else(|| anyhow::anyhow!("unknown key {name:?} (use names like KEY_F11)"))
}

pub fn optional(name: &str) -> anyhow::Result<Option<u16>> {
    if name.trim().is_empty() { Ok(None) } else { required(name).map(Some) }
}

/// Keys that put text into a chat or search field (see `typing`).
pub fn is_text_key(vk: u16) -> bool {
    let c = vk as u8;
    (vk < 0x100 && (c.is_ascii_uppercase() || c.is_ascii_digit()))
        || matches!(
            vk,
            km::VK_SPACE
                | km::VK_BACK
                | km::VK_OEM_1
                | km::VK_OEM_2
                | km::VK_OEM_3
                | km::VK_OEM_4
                | km::VK_OEM_5
                | km::VK_OEM_6
                | km::VK_OEM_7
                | km::VK_OEM_8
                | km::VK_OEM_102
                | km::VK_OEM_PLUS
                | km::VK_OEM_MINUS
                | km::VK_OEM_COMMA
                | km::VK_OEM_PERIOD
        )
}

/// Keys whose scan code needs the "extended" flag when sent.
pub fn extended(vk: u16) -> bool {
    matches!(
        vk,
        km::VK_INSERT
            | km::VK_DELETE
            | km::VK_HOME
            | km::VK_END
            | km::VK_PRIOR
            | km::VK_NEXT
            | km::VK_UP
            | km::VK_DOWN
            | km::VK_LEFT
            | km::VK_RIGHT
            | km::VK_DIVIDE
            | km::VK_NUMLOCK
            | km::VK_RCONTROL
            | km::VK_RMENU
            | km::VK_SNAPSHOT
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(vk("KEY_F11"), Some(km::VK_F11));
        assert_eq!(vk("f1"), Some(km::VK_F1));
        assert_eq!(vk("KEY_M"), Some(b'M' as u16));
        assert_eq!(vk("KEY_7"), Some(b'7' as u16));
        assert_eq!(vk("KEY_KP3"), Some(km::VK_NUMPAD3));
        assert_eq!(vk("KEY_KPPLUS"), Some(km::VK_ADD));
        assert_eq!(vk("KEY_NOPE"), None);
        assert!(is_text_key(b'M' as u16));
        assert!(is_text_key(km::VK_SPACE));
        assert!(!is_text_key(km::VK_F11));
        assert!(!is_text_key(km::VK_ADD));
    }
}
