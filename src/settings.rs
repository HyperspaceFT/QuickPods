//! Settings in %APPDATA%\QuickPods\settings.ini and the "start with Windows"
//! entry under HKCU\...\Run.

use std::path::PathBuf;

use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::Globalization::GetUserDefaultUILanguage;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_SZ, RRF_RT_REG_SZ, RegCloseKey, RegDeleteValueW,
    RegGetValueW, RegOpenKeyExW, RegSetValueExW,
};
use windows::core::{HSTRING, w};

use crate::gamemic;
use crate::hotkey::Hotkey;

const RUN_KEY: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: windows::core::PCWSTR = w!("QuickPods");

/// Language of the tray menu, notifications and settings window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    /// Chinese when the Windows display language is Chinese, else English.
    System,
    Chinese,
    English,
}

impl Language {
    pub fn is_chinese(self) -> bool {
        match self {
            Language::System => (unsafe { GetUserDefaultUILanguage() } & 0x3FF) == 0x04, // LANG_CHINESE
            Language::Chinese => true,
            Language::English => false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Settings {
    /// Bluetooth address of the headset the tray icon controls.
    pub device: Option<u64>,
    /// Connect when the case lid is opened nearby (off by default: it would
    /// also take the AirPods away from a phone that is using them).
    pub auto_connect: bool,
    /// Pause playback when a bud is taken out of an ear, resume when it goes back.
    pub auto_pause: bool,
    /// Notify when a bud in use drops to 20 % and to 10 %.
    pub low_battery: bool,
    /// Windows' own notifications instead of the animated card.
    pub system_notify: bool,
    pub language: Language,
    /// Global shortcut that connects / disconnects; None turns it off.
    pub hotkey: Option<Hotkey>,
    /// Move the default microphone off a Bluetooth headset while one of
    /// `game_apps` runs (gamemic.rs).
    pub game_mic: bool,
    /// Program names ("cs2.exe").
    pub game_apps: Vec<String>,
    /// Endpoint id of the microphone to use; None picks the built-in one.
    pub game_mic_device: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            device: None,
            auto_connect: false,
            auto_pause: false,
            low_battery: true,
            system_notify: false,
            language: Language::System,
            hotkey: Some(Hotkey::DEFAULT),
            game_mic: false,
            game_apps: gamemic::DEFAULT_APPS.iter().map(|s| s.to_string()).collect(),
            game_mic_device: None,
        }
    }
}

fn path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("QuickPods").join("settings.ini"))
}

impl Settings {
    pub fn load() -> Self {
        let mut s = Settings::default();
        let Some(text) = path().and_then(|p| std::fs::read_to_string(p).ok()) else { return s };
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else { continue };
            match key.trim() {
                "device" => s.device = u64::from_str_radix(value.trim(), 16).ok(),
                "auto_connect" => s.auto_connect = value.trim() == "1",
                "auto_pause" => s.auto_pause = value.trim() == "1",
                "low_battery" => s.low_battery = value.trim() == "1",
                "system_notify" => s.system_notify = value.trim() == "1",
                "game_mic" => s.game_mic = value.trim() == "1",
                // Present but empty is an empty list, not the default one.
                "game_apps" => s.game_apps = gamemic::parse_apps(value),
                "game_mic_device" => s.game_mic_device = Some(value.trim().to_string()).filter(|v| !v.is_empty()),
                // Empty turns the shortcut off; something unreadable keeps the default.
                "hotkey" if value.trim().is_empty() => s.hotkey = None,
                "hotkey" => s.hotkey = Hotkey::parse(value).or(s.hotkey),
                "language" => {
                    s.language = match value.trim() {
                        "zh" => Language::Chinese,
                        "en" => Language::English,
                        _ => Language::System,
                    }
                }
                _ => {}
            }
        }
        s
    }

    pub fn save(&self) {
        let Some(p) = path() else { return };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let mut text = String::new();
        if let Some(d) = self.device {
            text.push_str(&format!("device={d:012x}\n"));
        }
        text.push_str(&format!("auto_connect={}\n", self.auto_connect as u8));
        text.push_str(&format!("auto_pause={}\n", self.auto_pause as u8));
        text.push_str(&format!("low_battery={}\n", self.low_battery as u8));
        text.push_str(&format!("system_notify={}\n", self.system_notify as u8));
        let language = match self.language {
            Language::System => "system",
            Language::Chinese => "zh",
            Language::English => "en",
        };
        text.push_str(&format!("language={language}\n"));
        let hotkey = self.hotkey.map(|k| k.to_string()).unwrap_or_default();
        text.push_str(&format!("hotkey={hotkey}\n"));
        text.push_str(&format!("game_mic={}\n", self.game_mic as u8));
        text.push_str(&format!("game_apps={}\n", self.game_apps.join(";")));
        text.push_str(&format!("game_mic_device={}\n", self.game_mic_device.as_deref().unwrap_or("")));
        let _ = std::fs::write(p, text);
    }
}

fn open_run_key(access: windows::Win32::System::Registry::REG_SAM_FLAGS) -> Option<HKEY> {
    let mut key = HKEY::default();
    (unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, access, &mut key) } == ERROR_SUCCESS).then_some(key)
}

pub fn autostart_enabled() -> bool {
    let mut size = 0u32;
    let found = unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE, RRF_RT_REG_SZ, None, None, Some(&mut size)) };
    found == ERROR_SUCCESS
}

/// Points an existing "start with Windows" entry at this copy of the exe, so
/// that moving the exe (into Program Files, say) does not leave Windows
/// starting the old copy.
pub fn refresh_autostart() {
    if autostart_enabled() {
        set_autostart(true);
    }
}

pub fn set_autostart(enable: bool) {
    let Some(key) = open_run_key(KEY_SET_VALUE | KEY_READ) else { return };
    unsafe {
        if enable {
            if let Ok(exe) = std::env::current_exe() {
                let command = HSTRING::from(format!("\"{}\"", exe.display()));
                let bytes = std::slice::from_raw_parts(command.as_ptr() as *const u8, (command.len() + 1) * 2);
                let _ = RegSetValueExW(key, RUN_VALUE, None, REG_SZ, Some(bytes));
            }
        } else {
            let _ = RegDeleteValueW(key, RUN_VALUE);
        }
        let _ = RegCloseKey(key);
    }
}
