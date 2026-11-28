//! Dark tray menu when Windows' app mode is dark. Win32 menus have no
//! documented dark mode; uxtheme.dll's SetPreferredAppMode (ordinal 135) and
//! FlushMenuThemes (ordinal 136), there since Windows 10 1809, are what
//! Explorer-style apps use to get one. Looked up by ordinal at run time and
//! skipped where they are missing, so the menu just stays light there.

use std::sync::OnceLock;

use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::core::{PCSTR, w};

type SetPreferredAppMode = unsafe extern "system" fn(mode: i32) -> i32;
type FlushMenuThemes = unsafe extern "system" fn();

/// PreferredAppMode::AllowDark: dark when Windows' app mode is dark.
const ALLOW_DARK: i32 = 1;
/// Windows 10 1809, the first build with these ordinals.
const FIRST_BUILD: u32 = 17763;

static FLUSH: OnceLock<Option<FlushMenuThemes>> = OnceLock::new();

/// Opts the process in; call once at startup on the UI thread.
pub fn allow() {
    FLUSH.get_or_init(|| unsafe {
        if windows_build()? < FIRST_BUILD {
            return None;
        }
        let uxtheme = LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let set_mode = GetProcAddress(uxtheme, PCSTR(135 as *const u8))?;
        let flush = GetProcAddress(uxtheme, PCSTR(136 as *const u8))?;
        let set_mode: SetPreferredAppMode = std::mem::transmute(set_mode);
        let flush: FlushMenuThemes = std::mem::transmute(flush);
        set_mode(ALLOW_DARK);
        flush();
        Some(flush)
    });
}

/// Before a menu opens: picks up a light / dark switch made since the last one.
pub fn refresh() {
    if let Some(Some(flush)) = FLUSH.get() {
        unsafe { flush() }
    }
}

fn windows_build() -> Option<u32> {
    let mut buffer = [0u16; 16];
    let mut size = size_of_val(&buffer) as u32;
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion"),
            w!("CurrentBuildNumber"),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
        .ok()
        .ok()?;
    }
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..len]).parse().ok()
}
