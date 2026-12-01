//! Where Windows finds QuickPods: "start with Windows" and the Start menu.
//!
//! Starting with Windows is a Task Scheduler task that runs at the user's
//! logon. Explorer starts the HKCU\...\Run entries one after another, at low
//! priority, once the desktop is up: on the author's machine QuickPods, the
//! last of a dozen, came up 3.5 minutes after logon, where tasks started at
//! logon were running within 10 s. A per-user logon task needs no
//! administrator rights. The Run entry is only the fallback when the task
//! cannot be made, and an existing one is moved over to a task.
//!
//! The Start menu entry is a shortcut in the user's Start menu Programs
//! folder, which is what Start's search finds.

use std::path::PathBuf;

use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IPersistFile};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_SAM_FLAGS, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegCloseKey,
    RegDeleteValueW, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
};
use windows::Win32::System::TaskScheduler::{ITaskService, TASK_CREATE_OR_UPDATE, TASK_LOGON_INTERACTIVE_TOKEN, TaskScheduler};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::{FOLDERID_Programs, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath, ShellLink};
use windows::core::{BSTR, HSTRING, Interface, PCWSTR, w};

use crate::log::log;

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: PCWSTR = w!("QuickPods");
/// Where Windows' "Startup apps" page records an entry it has turned off.
const STARTUP_APPROVED_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run");

fn exe() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

// ---------------------------------------------------------------- start with Windows

/// The task's name: one per user, since tasks share one machine-wide folder.
fn task_name() -> BSTR {
    let user = std::env::var("USERNAME").unwrap_or_default();
    BSTR::from(format!("QuickPods ({user})"))
}

fn tasks() -> windows::core::Result<windows::Win32::System::TaskScheduler::ITaskFolder> {
    unsafe {
        let service: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
        let none = VARIANT::default();
        service.Connect(&none, &none, &none, &none)?;
        service.GetFolder(&BSTR::from("\\"))
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The task: at this user's logon, at once and at normal priority (tasks
/// default to below normal), run this exe with no time limit, also on battery.
fn task_xml(exe: &str, dir: &str, user: &str) -> String {
    let (exe, dir, user) = (xml_escape(exe), xml_escape(dir), xml_escape(user));
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Starts QuickPods when you sign in.</Description></RegistrationInfo>
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>{exe}</Command><WorkingDirectory>{dir}</WorkingDirectory></Exec></Actions>
</Task>"#
    )
}

fn register_task() -> windows::core::Result<()> {
    let exe = exe().ok_or_else(windows::core::Error::empty)?;
    let dir = exe.parent().map(|d| d.display().to_string()).unwrap_or_default();
    let user = format!("{}\\{}", std::env::var("USERDOMAIN").unwrap_or_default(), std::env::var("USERNAME").unwrap_or_default());
    let xml = BSTR::from(task_xml(&exe.display().to_string(), &dir, &user));
    let none = VARIANT::default();
    unsafe { tasks()?.RegisterTask(&task_name(), &xml, TASK_CREATE_OR_UPDATE.0, &none, &none, TASK_LOGON_INTERACTIVE_TOKEN, &none) }
        .map(|_| ())
}

fn task_exists() -> bool {
    tasks().and_then(|f| unsafe { f.GetTask(&task_name()) }).is_ok()
}

fn delete_task() {
    if let Ok(folder) = tasks() {
        let _ = unsafe { folder.DeleteTask(&task_name(), 0) };
    }
}

fn open_run_key(access: REG_SAM_FLAGS) -> Option<HKEY> {
    let mut key = HKEY::default();
    (unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, access, &mut key) } == ERROR_SUCCESS).then_some(key)
}

/// A Run entry that Windows' "Startup apps" page has not turned off.
fn run_entry_on() -> bool {
    let mut size = 0u32;
    let found = unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE, RRF_RT_REG_SZ, None, None, Some(&mut size)) };
    if found != ERROR_SUCCESS {
        return false;
    }
    // 12 bytes; an odd first byte means turned off there.
    let mut state = [0u8; 12];
    let mut size = state.len() as u32;
    let read = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, STARTUP_APPROVED_KEY, RUN_VALUE, RRF_RT_REG_BINARY, None, Some(state.as_mut_ptr() as *mut _), Some(&mut size))
    };
    read != ERROR_SUCCESS || state[0] & 1 == 0
}

fn set_run_entry(enable: bool) {
    let Some(key) = open_run_key(KEY_SET_VALUE | KEY_READ) else { return };
    unsafe {
        if enable {
            if let Some(exe) = exe() {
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

pub fn enabled() -> bool {
    task_exists() || run_entry_on()
}

pub fn set_enabled(enable: bool) {
    if !enable {
        delete_task();
        set_run_entry(false);
        return;
    }
    match register_task() {
        Ok(()) => set_run_entry(false),
        Err(e) => {
            log(format!("start with Windows: no task ({}), using the Run entry", e.message()));
            set_run_entry(true);
        }
    }
}

/// At start: points "start with Windows" at this copy of the exe (moving the
/// exe into Program Files, say, must not leave Windows starting the old
/// copy), and moves a Run entry from earlier versions over to a task.
pub fn refresh() {
    if enabled() {
        set_enabled(true);
    }
}

// ---------------------------------------------------------------- Start menu

fn shortcut_path() -> Option<PathBuf> {
    unsafe {
        let folder = SHGetKnownFolderPath(&FOLDERID_Programs, KF_FLAG_DEFAULT, None).ok()?;
        let path = folder.to_string().ok();
        CoTaskMemFree(Some(folder.0 as *const _));
        Some(PathBuf::from(path?).join("QuickPods.lnk"))
    }
}

/// Puts a shortcut to this exe in the Start menu (replacing one that points
/// elsewhere), or removes it.
pub fn set_start_menu(show: bool) {
    let Some(path) = shortcut_path() else { return };
    if !show {
        let _ = std::fs::remove_file(path);
        return;
    }
    let Some(exe) = exe() else { return };
    let made = (|| unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(exe.as_os_str()))?;
        if let Some(dir) = exe.parent() {
            link.SetWorkingDirectory(&HSTRING::from(dir.as_os_str()))?;
        }
        link.SetDescription(w!("AirPods connect / disconnect and battery levels"))?;
        link.cast::<IPersistFile>()?.Save(&HSTRING::from(path.as_os_str()), true)
    })();
    if let Err(e) = made {
        log(format!("start menu shortcut: {}", e.message()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_xml_escapes_paths() {
        let xml = task_xml(r"C:\A&B\quickpods.exe", r"C:\A&B", r"PC\<me>");
        assert!(xml.contains(r"<Command>C:\A&amp;B\quickpods.exe</Command>"));
        assert!(xml.contains(r"<UserId>PC\&lt;me&gt;</UserId>"));
        assert!(xml.contains("<Priority>4</Priority>"));
    }
}
