//! Small append-only log at %LOCALAPPDATA%\QuickPods\quickpods.log, so that
//! connection problems can be diagnosed after the fact (and attached to bug
//! reports). Truncated when it grows past 512 KB.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::Mutex;

use windows::Win32::System::SystemInformation::GetLocalTime;

const MAX_SIZE: u64 = 512 * 1024;

static FILE: Mutex<Option<File>> = Mutex::new(None);

fn open() -> Option<File> {
    let dir = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("QuickPods");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("quickpods.log");
    let too_big = std::fs::metadata(&path).map(|m| m.len() > MAX_SIZE).unwrap_or(false);
    OpenOptions::new().create(true).append(!too_big).write(true).truncate(too_big).open(path).ok()
}

pub fn log(message: impl AsRef<str>) {
    let Ok(mut guard) = FILE.lock() else { return };
    if guard.is_none() {
        *guard = open();
    }
    if let Some(file) = guard.as_mut() {
        let t = unsafe { GetLocalTime() };
        let _ = writeln!(
            file,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} {}",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds,
            message.as_ref()
        );
    }
}
