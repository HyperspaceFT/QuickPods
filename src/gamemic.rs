//! "Use the computer's microphone in games": while a listed program runs,
//! Windows' default microphone is moved off a Bluetooth headset and onto the
//! computer's own, and moved back once the program has exited.
//!
//! A headset's microphone works only over hands-free, so a game that opens
//! it turns the headset's stereo into mono call audio for as long as voice
//! chat is on. With the computer's microphone the headset stays in stereo.

use std::mem::size_of;

use windows::Win32::Foundation::{CloseHandle, ERROR_NO_MORE_FILES};
use windows::Win32::Media::Audio::{ERole, eCommunications, eConsole, eMultimedia};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};

use crate::audio::{AudioStack, Microphone};
use crate::log::log;

/// Windows keeps a default per role; the Sound settings set the first two
/// together and the third as "default communication device".
const ROLES: [ERole; 3] = [eConsole, eMultimedia, eCommunications];

/// Programs listed until the user changes the list: Counter-Strike 2 and
/// Delta Force.
pub const DEFAULT_APPS: [&str; 2] = ["cs2.exe", "DeltaForceClient-Win64-Shipping.exe"];

#[derive(Default)]
pub struct GameMic {
    /// Per role (ROLES), what was switched.
    switched: [Option<Switched>; 3],
    /// The last failure logged, so that one repeating every tick is logged once.
    last_failure: Option<String>,
}

struct Switched {
    /// The headset microphone that was the default, to go back to.
    back: String,
    /// The microphone switched to.
    to: String,
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Keep,
    Switch,
    Restore,
    /// Someone chose another default meanwhile: theirs stands.
    Forget,
}

/// What to do for one role. While a game runs, a headset microphone that is
/// the default is switched to `target` (again after the headset reconnects).
/// Afterwards the headset's comes back once it is connected (Windows accepts
/// a disconnected one as the default, but ignores it: measured), unless the
/// default was changed from the one switched to meanwhile. `switched` is
/// what the role was switched to and whether its headset microphone is there.
fn step(game: bool, current: Option<&str>, current_is_headset: bool, switched: Option<(&str, bool)>, target: Option<&str>) -> Step {
    if game {
        return if current_is_headset && target.is_some() && current != target { Step::Switch } else { Step::Keep };
    }
    match (switched, current) {
        // Not switched, or the default could not be read just now.
        (None, _) | (_, None) => Step::Keep,
        (Some((to, _)), Some(current)) if current != to => Step::Forget,
        (Some((_, back_here)), _) => if back_here { Step::Restore } else { Step::Keep },
    }
}

impl GameMic {
    /// Call every few seconds. `chosen` is the microphone picked in the
    /// settings; None (or one that is not there now) picks one (see `pick`).
    pub fn update(&mut self, audio: &mut AudioStack, enabled: bool, apps: &[String], chosen: Option<&str>) {
        // An incomplete scan says nothing about a game's exit. Keep every
        // role unchanged until the next tick. Disabling still restores now.
        let game = if enabled {
            let Ok(active) = running(apps) else { return };
            active
        } else {
            false
        };
        if !game && self.switched.iter().all(Option::is_none) {
            return;
        }
        // Only a game needs the full list (to tell headset microphones apart).
        let mics = if game {
            let Ok(mics) = audio.microphones() else { return };
            mics
        } else {
            Vec::new()
        };
        let target = pick(&mics, chosen).map(|m| m.id.clone());
        for (i, &role) in ROLES.iter().enumerate() {
            let current = audio.default_microphone(role);
            let is_headset = current.as_ref().is_some_and(|c| mics.iter().any(|m| m.bluetooth && &m.id == c));
            let switched = self.switched[i].as_ref().map(|s| (s.to.as_str(), audio.is_active(&s.back)));
            match step(game, current.as_deref(), is_headset, switched, target.as_deref()) {
                Step::Switch => {
                    let (Some(to), Some(current)) = (target.clone(), current) else { continue };
                    match audio.set_default_microphone(&to, role) {
                        Ok(()) => {
                            log(format!("game mic: role {} -> {}", role.0, audio.endpoint_name(&to)));
                            // After a reconnect mid-game, still back to the first
                            // one, unless that endpoint is gone (offload stacks
                            // can make new ones per connection).
                            let back = self.switched[i].take().map(|s| s.back).filter(|b| audio.is_active(b)).unwrap_or(current);
                            self.switched[i] = Some(Switched { back, to });
                            self.last_failure = None;
                        }
                        Err(e) => self.failed(format!("switching role {}: {}", role.0, e.message())),
                    }
                }
                Step::Restore => {
                    let Some(s) = self.switched[i].take() else { continue };
                    let restored = audio.set_default_microphone(&s.back, role).is_ok()
                        && audio.default_microphone(role).as_deref() == Some(s.back.as_str());
                    if restored {
                        log(format!("game mic: role {} back to {}", role.0, audio.endpoint_name(&s.back)));
                        self.last_failure = None;
                    } else {
                        // Tried again next time.
                        self.failed(format!("restoring role {} to {}", role.0, audio.endpoint_name(&s.back)));
                        self.switched[i] = Some(s);
                    }
                }
                Step::Forget => {
                    self.switched[i] = None;
                    log(format!("game mic: role {} was changed meanwhile, left as it is", role.0));
                }
                Step::Keep => {}
            }
        }
    }

    /// One last try at putting back what was switched, as the app exits.
    /// A headset that is not connected cannot be made the default (see step).
    pub fn restore(&mut self, audio: &mut AudioStack) {
        for (slot, &role) in self.switched.iter_mut().zip(ROLES.iter()) {
            let Some(s) = slot.take() else { continue };
            if audio.default_microphone(role).as_deref() == Some(s.to.as_str()) {
                let ok = audio.set_default_microphone(&s.back, role).is_ok();
                log(format!("game mic: on exit, role {} back to {} ({})", role.0, audio.endpoint_name(&s.back), if ok { "ok" } else { "failed" }));
            }
        }
    }

    fn failed(&mut self, what: String) {
        if self.last_failure.as_ref() != Some(&what) {
            log(format!("game mic: failed {what}"));
            self.last_failure = Some(what);
        }
    }
}

/// The microphone to use instead of a headset's: the one chosen in the
/// settings while it is there, else the best ranked (built-in first) that
/// does not belong to a Bluetooth device.
fn pick<'a>(mics: &'a [Microphone], chosen: Option<&str>) -> Option<&'a Microphone> {
    let candidates = || mics.iter().filter(|m| !m.bluetooth);
    chosen
        .and_then(|id| candidates().find(|m| m.id == id))
        .or_else(|| candidates().fold(None, |best: Option<&Microphone>, m| if best.is_none_or(|b| m.rank > b.rank) { Some(m) } else { best }))
}

/// The program list as typed: names separated by semicolons, commas or new lines.
pub fn parse_apps(text: &str) -> Vec<String> {
    text.split([';', ',', '\n', '\r']).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
}

/// "cs2.exe", "CS2.EXE" and "cs2" all name the same program.
fn same_program(listed: &str, exe: &str) -> bool {
    let norm = |s: &str| {
        let s = s.trim().to_lowercase();
        s.strip_suffix(".exe").map(str::to_string).unwrap_or(s)
    };
    let listed = norm(listed);
    !listed.is_empty() && listed == norm(exe)
}

/// Whether any listed program is running.
fn running(apps: &[String]) -> windows::core::Result<bool> {
    if apps.is_empty() {
        return Ok(false);
    }
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?;
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut next = Process32FirstW(snapshot, &mut entry);
        let result = loop {
            if let Err(error) = next {
                break scan_end(error);
            }
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            let exe = String::from_utf16_lossy(&entry.szExeFile[..len]);
            if apps.iter().any(|a| same_program(a, &exe)) {
                break Ok(true);
            }
            next = Process32NextW(snapshot, &mut entry);
        };
        let _ = CloseHandle(snapshot);
        result
    }
}

fn scan_end(error: windows::core::Error) -> windows::core::Result<bool> {
    if error.code() == ERROR_NO_MORE_FILES.to_hresult() { Ok(false) } else { Err(error) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mic(id: &str, bluetooth: bool, rank: u8) -> Microphone {
        Microphone { id: id.into(), name: id.into(), bluetooth, rank }
    }

    #[test]
    fn only_a_complete_scan_reports_no_game() {
        use windows::Win32::Foundation::ERROR_ACCESS_DENIED;
        use windows::core::Error;

        assert!(!running(&[]).unwrap());
        assert!(!scan_end(Error::from_hresult(ERROR_NO_MORE_FILES.to_hresult())).unwrap());
        assert!(scan_end(Error::from_hresult(ERROR_ACCESS_DENIED.to_hresult())).is_err());
    }

    #[test]
    fn program_names() {
        assert!(same_program("cs2.exe", "cs2.exe"));
        assert!(same_program("CS2", "cs2.exe"));
        assert!(same_program(" cs2.EXE ", "Cs2.exe"));
        assert!(!same_program("cs2.exe", "cs2launcher.exe"));
        assert!(!same_program("", "cs2.exe"));
        assert_eq!(parse_apps("cs2.exe; DeltaForce.exe,\r\nfoo ;;"), ["cs2.exe", "DeltaForce.exe", "foo"]);
        assert!(parse_apps("  ").is_empty());
    }

    #[test]
    fn picks_the_built_in_microphone() {
        let mics = [mic("airpods", true, 2), mic("virtual", false, 0), mic("array", false, 3), mic("usb", false, 2)];
        assert_eq!(pick(&mics, None).map(|m| m.id.as_str()), Some("array"));
        assert_eq!(pick(&mics, Some("usb")).map(|m| m.id.as_str()), Some("usb"));
        // A chosen one that is gone, or a headset's, falls back to the best.
        assert_eq!(pick(&mics, Some("gone")).map(|m| m.id.as_str()), Some("array"));
        assert_eq!(pick(&mics, Some("airpods")).map(|m| m.id.as_str()), Some("array"));
        assert!(pick(&[mic("airpods", true, 2)], None).is_none());
    }

    #[test]
    fn steps() {
        let t = Some("array");
        // Game running, headset is the default: switch; already switched: keep.
        assert_eq!(step(true, Some("airpods"), true, None, t), Step::Switch);
        assert_eq!(step(true, Some("array"), false, Some(("array", true)), t), Step::Keep);
        // Reconnected mid-game and the default again: switch again.
        assert_eq!(step(true, Some("airpods"), true, Some(("array", true)), t), Step::Switch);
        // The user's own default that is no headset is left alone.
        assert_eq!(step(true, Some("usb"), false, None, t), Step::Keep);
        // Nothing to switch to.
        assert_eq!(step(true, Some("airpods"), true, None, None), Step::Keep);
        // Game over: back once the headset microphone is there.
        assert_eq!(step(false, Some("array"), false, Some(("array", true)), None), Step::Restore);
        assert_eq!(step(false, Some("array"), false, Some(("array", false)), None), Step::Keep);
        // Changed meanwhile: theirs stands. Unreadable just now: wait.
        assert_eq!(step(false, Some("usb"), false, Some(("array", true)), None), Step::Forget);
        assert_eq!(step(false, None, false, Some(("array", true)), None), Step::Keep);
        assert_eq!(step(false, Some("array"), false, None, None), Step::Keep);
    }
}
