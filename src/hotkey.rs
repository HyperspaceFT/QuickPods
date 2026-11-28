//! The global keyboard shortcut that connects / disconnects: stored in
//! settings.ini as text ("Ctrl+Alt+P"), edited in the settings window's
//! hotkey control, and registered with Windows by the tray window.

use std::fmt;

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey, UnregisterHotKey};

/// Modifier bits in the hotkey control's HKM_GETHOTKEY / HKM_SETHOTKEY word.
const HOTKEYF_SHIFT: u16 = 0x01;
const HOTKEYF_CONTROL: u16 = 0x02;
const HOTKEYF_ALT: u16 = 0x04;

/// Names for keys that are not a letter, digit or F-key; others are stored as hex.
const NAMES: [(u16, &str); 12] = [
    (0x20, "Space"),
    (0x21, "PageUp"),
    (0x22, "PageDown"),
    (0x23, "End"),
    (0x24, "Home"),
    (0x25, "Left"),
    (0x26, "Up"),
    (0x27, "Right"),
    (0x28, "Down"),
    (0x2D, "Insert"),
    (0x2E, "Delete"),
    (0x13, "Pause"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hotkey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// Virtual-key code.
    pub vk: u16,
}

impl Hotkey {
    /// Ctrl+Alt+P ("Pods"); Ctrl+Alt+A is taken by QQ's screenshot tool.
    pub const DEFAULT: Hotkey = Hotkey { ctrl: true, alt: true, shift: false, vk: b'P' as u16 };

    /// "Ctrl+Alt+P", "Shift+Alt+F9", "Ctrl+0x6B"; case and spaces do not matter.
    pub fn parse(text: &str) -> Option<Hotkey> {
        let mut key = Hotkey { ctrl: false, alt: false, shift: false, vk: 0 };
        for part in text.split('+').map(str::trim) {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" => key.ctrl = true,
                "alt" => key.alt = true,
                "shift" => key.shift = true,
                _ if key.vk == 0 => key.vk = vk_from_name(part)?,
                _ => return None,
            }
        }
        (key.vk != 0).then_some(key)
    }

    /// From the hotkey control's word: virtual key in the low byte, HOTKEYF_*
    /// in the high byte. None when the control is empty.
    pub fn from_control(word: u16) -> Option<Hotkey> {
        let (vk, mods) = (word & 0xFF, word >> 8);
        (vk != 0).then_some(Hotkey {
            ctrl: mods & HOTKEYF_CONTROL != 0,
            alt: mods & HOTKEYF_ALT != 0,
            shift: mods & HOTKEYF_SHIFT != 0,
            vk,
        })
    }

    pub fn to_control(self) -> u16 {
        let mods = (self.ctrl as u16 * HOTKEYF_CONTROL) | (self.alt as u16 * HOTKEYF_ALT) | (self.shift as u16 * HOTKEYF_SHIFT);
        (mods << 8) | (self.vk & 0xFF)
    }

    /// Registers the shortcut for `hwnd` under `id`, replacing what was there.
    /// False when another program already has it.
    pub fn register(self, hwnd: HWND, id: i32) -> bool {
        let mut mods = MOD_NOREPEAT;
        if self.ctrl {
            mods |= MOD_CONTROL;
        }
        if self.alt {
            mods |= MOD_ALT;
        }
        if self.shift {
            mods |= MOD_SHIFT;
        }
        unregister(hwnd, id);
        unsafe { RegisterHotKey(Some(hwnd), id, mods, self.vk as u32) }.is_ok()
    }
}

pub fn unregister(hwnd: HWND, id: i32) {
    unsafe {
        let _ = UnregisterHotKey(Some(hwnd), id);
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for (on, name) in [(self.ctrl, "Ctrl+"), (self.alt, "Alt+"), (self.shift, "Shift+")] {
            if on {
                f.write_str(name)?;
            }
        }
        match self.vk {
            0x30..=0x39 | 0x41..=0x5A => write!(f, "{}", self.vk as u8 as char),
            0x70..=0x87 => write!(f, "F{}", self.vk - 0x6F),
            vk => match NAMES.iter().find(|(code, _)| *code == vk) {
                Some((_, name)) => f.write_str(name),
                None => write!(f, "0x{vk:02X}"),
            },
        }
    }
}

fn vk_from_name(name: &str) -> Option<u16> {
    let upper = name.to_ascii_uppercase();
    if let [c] = upper.as_bytes()
        && c.is_ascii_alphanumeric()
    {
        return Some(*c as u16);
    }
    if let Some(n) = upper.strip_prefix('F').and_then(|n| n.parse::<u16>().ok())
        && (1..=24).contains(&n)
    {
        return Some(0x6F + n);
    }
    if let Some(hex) = upper.strip_prefix("0X") {
        return u16::from_str_radix(hex, 16).ok().filter(|vk| (1..=0xFE).contains(vk));
    }
    NAMES.iter().find(|(_, n)| n.eq_ignore_ascii_case(name)).map(|(code, _)| *code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_round_trip() {
        for text in ["Ctrl+Alt+P", "Shift+F9", "Ctrl+Shift+7", "Alt+Space", "Ctrl+0x6B"] {
            assert_eq!(Hotkey::parse(text).map(|k| k.to_string()).as_deref(), Some(text));
        }
        assert_eq!(Hotkey::parse(" ctrl + alt + p "), Some(Hotkey::DEFAULT));
        assert_eq!(Hotkey::DEFAULT.to_string(), "Ctrl+Alt+P");
    }

    #[test]
    fn rejects_nonsense() {
        for text in ["", "Ctrl+Alt", "Ctrl+P+Q", "Ctrl+F25", "Ctrl+Hyper", "Ctrl+0x0"] {
            assert_eq!(Hotkey::parse(text), None, "{text}");
        }
    }

    #[test]
    fn control_word_round_trip() {
        // HKM_GETHOTKEY for Ctrl+Alt+P: 'P' (0x50) with HOTKEYF_CONTROL | HOTKEYF_ALT.
        assert_eq!(Hotkey::from_control(0x0650), Some(Hotkey::DEFAULT));
        assert_eq!(Hotkey::DEFAULT.to_control(), 0x0650);
        assert_eq!(Hotkey::from_control(0), None);
    }
}
