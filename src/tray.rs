//! Tray icon: left click connects / disconnects the selected headset, right
//! click opens the menu. Connect and disconnect run on worker threads; BLE
//! advertisements arrive on thread-pool threads. Both report back to the UI
//! thread with posted messages, and only the UI thread touches `App`.

use std::cell::RefCell;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Globalization::GetUserDefaultUILanguage;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

use crate::audio::{AudioStack, ConnectError, Headset, Status};
use crate::ble::{self, Battery, PodsAdvertisement};
use crate::log::log;
use crate::settings::{self, Settings};

const WM_TRAY: u32 = WM_APP + 1;
const WM_BLE: u32 = WM_APP + 2;
const WM_OP_DONE: u32 = WM_APP + 3;
/// Posted by a second copy that found this one already running.
const WM_SECOND_INSTANCE: u32 = WM_APP + 4;
const CLASS_NAME: PCWSTR = w!("QuickPodsTray");
const TIMER_STATUS: usize = 1;
const STATUS_INTERVAL_MS: u32 = 3000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(40);
/// AirPods count as newly taken out / case opened after this long unseen.
const ABSENCE: Duration = Duration::from_secs(15);
/// Ignore advertisements weaker than this (someone else's AirPods nearby).
const MIN_RSSI: i16 = -70;
/// Battery readings older than this are not shown.
const BATTERY_MAX_AGE: Duration = Duration::from_secs(600);

const ID_TOGGLE: usize = 1;
const ID_AUTO_CONNECT: usize = 2;
const ID_AUTOSTART: usize = 3;
const ID_EXIT: usize = 9;
const ID_DEVICE_BASE: usize = 100;

static HWND_RAW: AtomicIsize = AtomicIsize::new(0);
static ADS: Mutex<Vec<PodsAdvertisement>> = Mutex::new(Vec::new());
static OP_RESULT: Mutex<Option<OpResult>> = Mutex::new(None);

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

enum Job {
    /// Reads every endpoint once so that later connects start with a warm cache.
    Warm,
    Connect(Headset),
    Disconnect(Headset),
}

/// One long-lived worker thread owns its own AudioStack (COM objects are not
/// Send), so connect and disconnect reuse its COM setup and endpoint cache
/// instead of rebuilding them for every click.
fn worker() -> &'static Sender<Job> {
    static WORKER: OnceLock<Sender<Job>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (tx, rx) = channel::<Job>();
        std::thread::spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            let mut audio = AudioStack::new().ok();
            for job in rx {
                let result = match (&mut audio, job) {
                    (Some(a), Job::Warm) => {
                        let _ = a.discover();
                        continue;
                    }
                    (Some(a), Job::Connect(h)) => match a.connect(&h, CONNECT_TIMEOUT) {
                        Ok(took) => OpResult::Connected(took),
                        Err(e) => OpResult::ConnectFailed(describe(&e)),
                    },
                    (Some(a), Job::Disconnect(h)) => match a.disconnect(&h) {
                        Ok(()) => OpResult::Disconnected,
                        Err(e) => OpResult::DisconnectFailed(e.message().to_string()),
                    },
                    (None, Job::Warm) => continue,
                    (None, _) => OpResult::ConnectFailed("Windows audio is not available.".into()),
                };
                log(match &result {
                    OpResult::Connected(took) => format!("connected in {} ms", took.as_millis()),
                    OpResult::ConnectFailed(why) => format!("connect failed: {why}"),
                    OpResult::Disconnected => "disconnected".to_string(),
                    OpResult::DisconnectFailed(why) => format!("disconnect failed: {why}"),
                });
                if let Ok(mut slot) = OP_RESULT.lock() {
                    *slot = Some(result);
                }
                post(WM_OP_DONE);
            }
        });
        tx
    })
}

enum OpResult {
    Connected(Duration),
    ConnectFailed(String),
    Disconnected,
    DisconnectFailed(String),
}

struct App {
    hwnd: HWND,
    zh: bool,
    taskbar_created: u32,
    audio: AudioStack,
    headsets: Vec<Headset>,
    settings: Settings,
    status: Status,
    battery: Option<(Battery, Instant)>,
    last_ad: Option<Instant>,
    busy: bool,
    icon_on: HICON,
    icon_off: HICON,
    _watcher: Option<ble::Watcher>,
}

/// Loads an icon embedded by build.rs (assets/quickpods.rc) at tray size.
fn load_icon(instance: HINSTANCE, id: u16) -> HICON {
    unsafe {
        LoadImageW(
            Some(instance),
            PCWSTR(id as usize as *const u16),
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_DEFAULTCOLOR,
        )
        .map(|h| HICON(h.0))
        .or_else(|_| LoadIconW(None, IDI_APPLICATION))
        .unwrap_or_default()
    }
}

pub fn run() -> windows::core::Result<()> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        RegisterClassW(&class);
        // A hidden top-level window (not message-only) so that it receives the
        // TaskbarCreated broadcast after Explorer restarts.
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS_NAME,
            w!("QuickPods"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        HWND_RAW.store(hwnd.0 as isize, Ordering::SeqCst);
        // Lets a second copy reach this one even when only one of them runs
        // elevated (UIPI drops posted messages from lower integrity otherwise).
        let _ = ChangeWindowMessageFilterEx(hwnd, WM_SECOND_INSTANCE, MSGFLT_ALLOW, None);

        let mut app = App {
            hwnd,
            zh: GetUserDefaultUILanguage() & 0x3FF == 0x04, // LANG_CHINESE
            taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
            audio: AudioStack::new()?,
            headsets: Vec::new(),
            settings: Settings::load(),
            status: Status::default(),
            battery: None,
            last_ad: None,
            busy: false,
            icon_on: load_icon(instance.into(), 1),
            icon_off: load_icon(instance.into(), 2),
            _watcher: None,
        };
        settings::refresh_autostart();
        app.rediscover();
        app._watcher = ble::start(|ad| {
            if let Ok(mut ads) = ADS.lock() {
                ads.push(ad);
            }
            post(WM_BLE);
        })
        .ok();
        app.add_icon();
        app.refresh_status();
        let _ = worker().send(Job::Warm);
        APP.with(|a| *a.borrow_mut() = Some(app));
        SetTimer(Some(hwnd), TIMER_STATUS, STATUS_INTERVAL_MS, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        APP.with(|a| {
            if let Some(app) = a.borrow_mut().take() {
                app.remove_icon();
            }
        });
    }
    Ok(())
}

/// Called by a second copy before it exits: the running copy says so in a
/// notification, instead of the second launch silently doing nothing.
pub fn notify_running_instance() {
    unsafe {
        if let Ok(hwnd) = FindWindowW(CLASS_NAME, None) {
            let _ = PostMessageW(Some(hwnd), WM_SECOND_INSTANCE, WPARAM(0), LPARAM(0));
        }
    }
}

fn post(msg: u32) {
    let raw = HWND_RAW.load(Ordering::SeqCst);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(raw as *mut _)), msg, WPARAM(0), LPARAM(0));
        }
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let handled = APP.with(|cell| {
        // Re-entrancy (e.g. messages pumped by TrackPopupMenu) finds the cell
        // borrowed; those messages fall through to DefWindowProc.
        let Ok(mut guard) = cell.try_borrow_mut() else { return false };
        let Some(app) = guard.as_mut() else { return false };
        app.handle(msg, lparam)
    });
    if handled { LRESULT(0) } else { unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) } }
}

impl App {
    fn t(&self, zh: &'static str, en: &'static str) -> &'static str {
        if self.zh { zh } else { en }
    }

    fn handle(&mut self, msg: u32, lparam: LPARAM) -> bool {
        match msg {
            WM_TRAY => match lparam.0 as u32 {
                WM_LBUTTONUP => self.toggle(),
                WM_RBUTTONUP => self.show_menu(),
                _ => {}
            },
            WM_TIMER => self.refresh_status(),
            WM_BLE => self.on_advertisements(),
            WM_OP_DONE => self.on_op_done(),
            WM_SECOND_INSTANCE => self.on_second_instance(),
            WM_DESTROY => unsafe { PostQuitMessage(0) },
            m if m == self.taskbar_created => self.add_icon(),
            _ => return false,
        }
        true
    }

    fn selected(&self) -> Option<&Headset> {
        let wanted = self.settings.device;
        self.headsets
            .iter()
            .find(|h| Some(h.address) == wanted)
            .or_else(|| self.headsets.iter().find(|h| h.is_apple()))
            .or(self.headsets.first())
    }

    fn rediscover(&mut self) {
        if let Ok(mut list) = self.audio.discover() {
            list.sort_by_key(|h| (!h.is_apple(), h.name.to_lowercase()));
            self.headsets = list;
        }
    }

    fn refresh_status(&mut self) {
        let Some(headset) = self.selected().cloned() else {
            self.status = Status::default();
            self.update_tip();
            return;
        };
        if let Ok(status) = self.audio.status(&headset) {
            self.status = status;
        }
        self.update_tip();
    }

    fn toggle(&mut self) {
        if self.busy {
            return;
        }
        self.rediscover();
        let Some(headset) = self.selected().cloned() else {
            let (title, text) = (self.t("未找到耳机", "No headset found"), self.t("请先在 Windows 蓝牙设置里配对 AirPods。", "Pair your AirPods in Windows Bluetooth settings first."));
            self.balloon(title, text);
            return;
        };
        let job = if self.audio.status(&headset).map(|s| s.stereo).unwrap_or(false) {
            Job::Disconnect(headset)
        } else {
            Job::Connect(headset)
        };
        if worker().send(job).is_ok() {
            self.busy = true;
            self.update_tip();
        }
    }

    fn on_op_done(&mut self) {
        self.busy = false;
        let result = OP_RESULT.lock().ok().and_then(|mut r| r.take());
        let name = self.selected().map(|h| h.name.clone()).unwrap_or_default();
        match result {
            Some(OpResult::Connected(took)) => {
                let text = if self.zh {
                    format!("{name} 已连接（{:.1} 秒）", took.as_secs_f32())
                } else {
                    format!("{name} connected ({:.1} s)", took.as_secs_f32())
                };
                self.balloon("QuickPods", &text);
            }
            Some(OpResult::ConnectFailed(why)) => {
                let title = self.t("连接失败", "Could not connect");
                self.balloon(title, &why);
            }
            Some(OpResult::DisconnectFailed(why)) => {
                let title = self.t("断开失败", "Could not disconnect");
                self.balloon(title, &why);
            }
            Some(OpResult::Disconnected) | None => {}
        }
        self.refresh_status();
    }

    fn on_second_instance(&self) {
        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
        let text = if self.zh {
            format!("已经在托盘里运行了。正在运行的是：\n{exe}")
        } else {
            format!("Already running in the tray, from:\n{exe}")
        };
        self.balloon("QuickPods", &text);
    }

    fn on_advertisements(&mut self) {
        let ads: Vec<PodsAdvertisement> = ADS.lock().map(|mut a| std::mem::take(&mut *a)).unwrap_or_default();
        let Some(headset) = self.selected().cloned() else { return };
        let Some(pid) = headset.pid else { return };
        let mut appeared = false;
        for ad in ads.into_iter().filter(|a| a.model == pid && a.rssi >= MIN_RSSI) {
            if self.last_ad.is_none_or(|t| ad.seen.duration_since(t) > ABSENCE) {
                appeared = true;
            }
            self.last_ad = Some(ad.seen);
            self.battery = Some((ad.battery, ad.seen));
        }
        self.update_tip();
        if appeared {
            log(format!(
                "advertisement: {} appeared (auto-connect {}, busy {}, stereo {})",
                headset.name, self.settings.auto_connect, self.busy, self.status.stereo
            ));
        }
        if appeared && self.settings.auto_connect && !self.busy && !self.status.stereo {
            self.toggle();
        }
    }

    fn show_menu(&mut self) {
        self.rediscover();
        self.refresh_status();
        unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            let selected = self.selected().map(|h| h.address);
            for (i, h) in self.headsets.iter().enumerate() {
                let flags = if Some(h.address) == selected { MF_STRING | MF_CHECKED } else { MF_STRING };
                let _ = AppendMenuW(menu, flags, ID_DEVICE_BASE + i, &HSTRING::from(h.name.as_str()));
            }
            if self.headsets.is_empty() {
                let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, &HSTRING::from(self.t("没有已配对的耳机", "No paired headset")));
            }
            let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, &HSTRING::from(self.status_line()));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let toggle = if self.busy {
                self.t("正在处理…", "Working…")
            } else if self.status.stereo {
                self.t("断开", "Disconnect")
            } else {
                self.t("连接", "Connect")
            };
            let grayed = if self.busy || self.headsets.is_empty() { MF_GRAYED } else { MF_ENABLED };
            let _ = AppendMenuW(menu, MF_STRING | grayed, ID_TOGGLE, &HSTRING::from(toggle));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let check = |on: bool| if on { MF_STRING | MF_CHECKED } else { MF_STRING };
            let _ = AppendMenuW(menu, check(self.settings.auto_connect), ID_AUTO_CONNECT, &HSTRING::from(self.t("打开充电盒时自动连接", "Connect when the case opens")));
            let _ = AppendMenuW(menu, check(settings::autostart_enabled()), ID_AUTOSTART, &HSTRING::from(self.t("开机启动", "Start with Windows")));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, ID_EXIT, &HSTRING::from(self.t("退出", "Exit")));

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            // Required so the menu closes when the user clicks elsewhere.
            let _ = SetForegroundWindow(self.hwnd);
            let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, pt.x, pt.y, None, self.hwnd, None).0 as usize;
            let _ = DestroyMenu(menu);
            self.on_command(cmd);
        }
    }

    fn on_command(&mut self, cmd: usize) {
        match cmd {
            ID_TOGGLE => self.toggle(),
            ID_AUTO_CONNECT => {
                self.settings.auto_connect = !self.settings.auto_connect;
                self.settings.save();
            }
            ID_AUTOSTART => settings::set_autostart(!settings::autostart_enabled()),
            // Quit here rather than in WM_DESTROY: this runs inside handle(),
            // so the WM_DESTROY that DestroyWindow sends finds APP borrowed and
            // goes to DefWindowProc, and the process would stay alive.
            ID_EXIT => unsafe {
                self.remove_icon();
                let _ = DestroyWindow(self.hwnd);
                PostQuitMessage(0);
            },
            c if c >= ID_DEVICE_BASE && c < ID_DEVICE_BASE + self.headsets.len() => {
                self.settings.device = Some(self.headsets[c - ID_DEVICE_BASE].address);
                self.settings.save();
                self.battery = None;
                self.last_ad = None;
                self.refresh_status();
            }
            _ => {}
        }
    }

    fn status_line(&self) -> String {
        let state = if self.busy {
            self.t("正在处理…", "Working…")
        } else if self.status.stereo {
            self.t("已连接", "Connected")
        } else {
            self.t("未连接", "Not connected")
        };
        match self.battery_text() {
            Some(b) => format!("{state} · {b}"),
            None => state.to_string(),
        }
    }

    fn battery_text(&self) -> Option<String> {
        let (b, seen) = self.battery?;
        if seen.elapsed() > BATTERY_MAX_AGE {
            return None;
        }
        let (l, r, c) = if self.zh { ("左", "右", "盒") } else { ("L", "R", "Case") };
        let part = |label: &str, level: Option<u8>, charging: bool| {
            level.map(|p| format!("{label} {p}%{}", if charging { "⚡" } else { "" }))
        };
        let parts: Vec<String> = [part(l, b.left, b.charging_left), part(r, b.right, b.charging_right), part(c, b.case, b.charging_case)]
            .into_iter()
            .flatten()
            .collect();
        (!parts.is_empty()).then(|| parts.join(" "))
    }

    fn icon_data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            ..Default::default()
        }
    }

    fn add_icon(&mut self) {
        let mut nid = self.icon_data();
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY;
        nid.hIcon = self.current_icon();
        copy_wide(&mut nid.szTip, &self.tip());
        unsafe {
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        }
    }

    fn remove_icon(&self) {
        let nid = self.icon_data();
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }

    fn tip(&self) -> String {
        match self.selected() {
            Some(h) => format!("QuickPods\n{}\n{}", h.name, self.status_line()),
            None => format!("QuickPods\n{}", self.t("没有已配对的耳机", "No paired headset")),
        }
    }

    /// Colored while stereo audio is connected, grey otherwise.
    fn current_icon(&self) -> HICON {
        if self.status.stereo { self.icon_on } else { self.icon_off }
    }

    fn update_tip(&self) {
        let mut nid = self.icon_data();
        nid.uFlags = NIF_TIP | NIF_ICON;
        nid.hIcon = self.current_icon();
        copy_wide(&mut nid.szTip, &self.tip());
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    fn balloon(&self, title: &str, text: &str) {
        let mut nid = self.icon_data();
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = NIIF_INFO;
        copy_wide(&mut nid.szInfoTitle, title);
        copy_wide(&mut nid.szInfo, text);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }
}

fn describe(e: &ConnectError) -> String {
    match e {
        ConnectError::NotSupported => "The Bluetooth audio driver did not accept the connect request.".into(),
        ConnectError::Timeout => "No audio within 40 s. Are the AirPods out of the case and nearby?".into(),
        ConnectError::Windows(e) => e.message().to_string(),
    }
}

/// Copies `text` into a fixed, NUL-terminated UTF-16 buffer, truncating.
fn copy_wide(dst: &mut [u16], text: &str) {
    let mut n = 0;
    for unit in text.encode_utf16().take(dst.len() - 1) {
        dst[n] = unit;
        n += 1;
    }
    dst[n] = 0;
}
