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
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

use crate::audio::{AudioStack, ConnectError, Headset, Status};
use crate::autopause::AutoPause;
use crate::autostart;
use crate::ble::{self, Battery, PodsAdvertisement, Senders, Wear};
use crate::darkmenu;
use crate::gamemic::{self, GameMic};
use crate::hotkey::{self, Hotkey};
use crate::log::log;
use crate::media;
use crate::popup::{self, Content, Glyph, Ring};
use crate::settings::{Language, Settings};
use crate::settings_window::{
    self, SET_AUTO_CONNECT, SET_AUTO_PAUSE, SET_AUTOSTART, SET_GAME_APPS, SET_GAME_MIC, SET_GAME_MIC_DEVICE, SET_HOTKEY,
    SET_LANGUAGE, SET_LOW_BATTERY, SET_START_MENU, SET_SYSTEM_NOTIFY, WM_SETTING,
};

const WM_TRAY: u32 = WM_APP + 1;
const WM_BLE: u32 = WM_APP + 2;
const WM_OP_DONE: u32 = WM_APP + 3;
/// Posted by a second copy that found this one already running.
const WM_SECOND_INSTANCE: u32 = WM_APP + 4;
const CLASS_NAME: PCWSTR = w!("QuickPodsTray");
const TIMER_STATUS: usize = 1;
/// RegisterHotKey id of the connect / disconnect shortcut.
const HOTKEY_ID: i32 = 1;
const STATUS_INTERVAL_MS: u32 = 3000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(40);
/// AirPods count as newly taken out / case opened after this long unseen.
const ABSENCE: Duration = Duration::from_secs(15);
/// After the user disconnects, auto-connect waits until the AirPods have been
/// unseen this long (taken away, or put in the case). Worn, in range and not
/// connected, their broadcasts at MIN_RSSI_CONNECTED came at most 6.8 s apart
/// (measured 2026-12, 106 in 3 min), so a gap this long is not a few lost
/// broadcasts.
const HOLD_ABSENCE: Duration = Duration::from_secs(60);
/// A BLE watcher that stops sooner than this after starting is failing.
const WATCHER_STABLE: Duration = Duration::from_secs(30);
/// Ignore advertisements weaker than this (someone else's AirPods nearby).
const MIN_RSSI: i16 = -70;
/// While connected, buds in the ears read about -70 to -76 (the head is in the
/// way), so their broadcasts need a looser limit to follow wear and battery.
const MIN_RSSI_CONNECTED: i16 = -85;
/// Battery readings older than this are not shown.
const BATTERY_MAX_AGE: Duration = Duration::from_secs(600);
/// "One bud out" is believed only after the case has said so for this long.
const ONE_OUT_SETTLE: Duration = Duration::from_secs(20);
/// Cards show batteries only from a reading this recent.
const CARD_BATTERY_AGE: Duration = Duration::from_secs(60);
/// Battery levels (percent) that each get one notification on the way down.
const LOW_LEVELS: [u8; 2] = [20, 10];
/// Above this, low-battery notifications are armed again,
const LOW_REARM: u8 = 30;
/// but not sooner than this after the last one.
const LOW_COOLDOWN: Duration = Duration::from_secs(30 * 60);

const ID_TOGGLE: usize = 1;
const ID_SETTINGS: usize = 2;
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
                        Err(e) => OpResult::ConnectFailed(Some(e)),
                    },
                    (Some(a), Job::Disconnect(h)) => match a.disconnect(&h) {
                        Ok(()) => OpResult::Disconnected,
                        Err(e) => OpResult::DisconnectFailed(e.message().to_string()),
                    },
                    (None, Job::Warm) => continue,
                    (None, _) => OpResult::ConnectFailed(None),
                };
                log(match &result {
                    OpResult::Connected(took) => format!("connected in {} ms", took.as_millis()),
                    OpResult::ConnectFailed(why) => format!("connect failed: {}", describe(why.as_ref(), false)),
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
    /// None: Windows audio is not available. Described in the tray's
    /// language once it reaches the tray.
    ConnectFailed(Option<ConnectError>),
    Disconnected,
    DisconnectFailed(String),
}

struct Pending {
    address: u64,
    /// Automatic failures are only logged: the buds may be in a phone's use.
    automatic: bool,
}

impl Pending {
    fn matches(&self, selected: Option<u64>) -> bool {
        selected == Some(self.address)
    }
}

/// Count absence from the successful disconnect or the latest nearby
/// broadcast, whichever is later. Queued advertisements can predate either.
#[derive(Default)]
struct DisconnectHold(Option<Instant>);

impl DisconnectHold {
    fn heard(&mut self, seen: Instant) -> bool {
        let Some(last) = self.0 else { return false };
        let released = seen.saturating_duration_since(last) > HOLD_ABSENCE;
        self.0 = (!released).then_some(last.max(seen));
        released
    }
}

#[derive(Default)]
struct LowBattery {
    // Per bud: lowest threshold notified and time of that notification.
    notified: [Option<(u8, Instant)>; 2],
}

impl LowBattery {
    fn check(&mut self, battery: &Battery, now: Instant) -> Option<u8> {
        let buds = [(battery.left, battery.charging_left), (battery.right, battery.charging_right)];
        // Consume both crossings, but only show one card for the lower level.
        self.notified.iter_mut().zip(buds).filter_map(|(last, (level, charging))| {
            let level = level?;
            if level > LOW_REARM && last.is_some_and(|(_, at)| now.duration_since(at) > LOW_COOLDOWN) {
                *last = None;
            }
            if charging {
                return None;
            }
            let previous = last.map_or(100, |(threshold, _)| threshold);
            let crossed = LOW_LEVELS.into_iter().filter(|&t| level <= t && t < previous).min()?;
            *last = Some((crossed, now));
            Some(level)
        }).min()
    }
}

struct App {
    hwnd: HWND,
    zh: bool,
    taskbar_created: u32,
    audio: AudioStack,
    headsets: Vec<Headset>,
    settings: Settings,
    status: Status,
    /// The headset `status` was read from.
    status_for: Option<u64>,
    battery: Option<(Battery, Instant)>,
    last_ad: Option<Instant>,
    /// The headset the BLE state below belongs to.
    tracked: Option<u64>,
    /// Last status byte seen, to log changes.
    last_status: Option<u8>,
    wear: Option<Wear>,
    auto_pause: AutoPause,
    game_mic: GameMic,
    low: LowBattery,
    senders: Senders,
    /// Which buds report charging (in the case), and since when.
    charging_since: Option<((bool, bool), Instant)>,
    pending: Option<Pending>,
    /// The shortcut is registered (it can be off, or taken by another program).
    hotkey_ok: bool,
    icon_on: HICON,
    icon_off: HICON,
    /// The BLE watcher and when it was started.
    watcher: Option<(ble::Watcher, Instant)>,
    /// Starting the watcher fails, or it keeps stopping (logged once).
    watcher_failed: bool,
    hold: DisconnectHold,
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
        darkmenu::allow();

        let mut app = App {
            hwnd,
            zh: false,
            taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
            audio: AudioStack::new()?,
            headsets: Vec::new(),
            settings: Settings::load(),
            status: Status::default(),
            status_for: None,
            battery: None,
            last_ad: None,
            tracked: None,
            last_status: None,
            wear: None,
            auto_pause: AutoPause::default(),
            game_mic: GameMic::default(),
            low: LowBattery::default(),
            senders: Senders::default(),
            charging_since: None,
            pending: None,
            hotkey_ok: false,
            icon_on: load_icon(instance.into(), 1),
            icon_off: load_icon(instance.into(), 2),
            watcher: None,
            watcher_failed: false,
            hold: DisconnectHold::default(),
        };
        autostart::refresh();
        autostart::set_start_menu(app.settings.start_menu);
        app.zh = app.settings.language.is_chinese();
        app.rediscover();
        app.check_watcher();
        app.add_icon();
        app.apply_hotkey();
        app.refresh_status();
        let _ = worker().send(Job::Warm);
        APP.with(|a| *a.borrow_mut() = Some(app));
        SetTimer(Some(hwnd), TIMER_STATUS, STATUS_INTERVAL_MS, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if settings_window::is_dialog_message(&msg) {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        APP.with(|a| {
            if let Some(mut app) = a.borrow_mut().take() {
                app.game_mic.restore(&mut app.audio);
                app.remove_icon();
            }
        });
        popup::shutdown();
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

enum Handled {
    Yes,
    No,
    /// The tray menu, to be shown with APP released.
    Menu(Menu),
}

/// A built tray menu, and the headset address behind each device item.
struct Menu {
    handle: HMENU,
    devices: Vec<u64>,
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| {
        // Re-entrancy (messages sent while a handler runs) finds the cell
        // borrowed; the caller then falls back to DefWindowProc.
        let mut guard = cell.try_borrow_mut().ok()?;
        guard.as_mut().map(f)
    })
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match with_app(|app| app.handle(msg, wparam, lparam)) {
        Some(Handled::Yes) => LRESULT(0),
        Some(Handled::Menu(menu)) => {
            // TrackPopupMenu runs its own message loop until the menu closes.
            // With APP released, what arrives meanwhile (a finished connect,
            // advertisements, the status timer) is handled, not dropped.
            let cmd = track_menu(hwnd, menu.handle);
            with_app(|app| app.on_command(cmd, &menu.devices));
            LRESULT(0)
        }
        Some(Handled::No) | None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Shows the menu at the cursor and returns the chosen item (0 for none).
fn track_menu(hwnd: HWND, menu: HMENU) -> usize {
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // Required so the menu closes when the user clicks elsewhere.
        let _ = SetForegroundWindow(hwnd);
        darkmenu::refresh();
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, pt.x, pt.y, None, hwnd, None).0 as usize;
        let _ = DestroyMenu(menu);
        cmd
    }
}

impl App {
    fn t(&self, zh: &'static str, en: &'static str) -> &'static str {
        if self.zh { zh } else { en }
    }

    fn handle(&mut self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Handled {
        match msg {
            WM_SETTING => self.on_setting(wparam.0, lparam.0),
            WM_TRAY => match lparam.0 as u32 {
                WM_LBUTTONUP => self.toggle(),
                WM_RBUTTONUP => return self.build_menu().map_or(Handled::Yes, Handled::Menu),
                _ => {}
            },
            WM_TIMER => {
                self.check_watcher();
                self.refresh_status();
                self.update_game_mic();
            }
            WM_HOTKEY if wparam.0 == HOTKEY_ID as usize => self.toggle(),
            WM_BLE => self.on_advertisements(),
            WM_OP_DONE => self.on_op_done(),
            WM_SECOND_INSTANCE => self.on_second_instance(),
            // Signing out or shutting down ends the process without the
            // message loop finishing: put the microphone back now.
            WM_ENDSESSION if wparam.0 != 0 => self.game_mic.restore(&mut self.audio),
            WM_DESTROY => unsafe { PostQuitMessage(0) },
            m if m == self.taskbar_created => self.add_icon(),
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn selected(&self) -> Option<&Headset> {
        let wanted = self.settings.device;
        self.headsets
            .iter()
            .find(|h| Some(h.address) == wanted)
            .or_else(|| self.headsets.iter().find(|h| h.is_apple()))
            .or(self.headsets.first())
    }

    /// Starts listening for broadcasts, and starts again when Windows has
    /// stopped the watcher (ble::Watcher::stopped) or it could not start (no
    /// radio yet). Logs only changes, not every retry: a watcher that stops
    /// again within WATCHER_STABLE counts as failing, like one that does not
    /// start, until one keeps running that long.
    fn check_watcher(&mut self) {
        if let Some((w, since)) = &self.watcher
            && !w.stopped()
        {
            if self.watcher_failed && since.elapsed() >= WATCHER_STABLE {
                self.watcher_failed = false;
                log("BLE watcher running again");
            }
            return;
        }
        if let Some((_, since)) = self.watcher.take() {
            if since.elapsed() >= WATCHER_STABLE {
                log("BLE watcher stopped; starting it again");
            } else if !self.watcher_failed {
                self.watcher_failed = true;
                log("BLE watcher keeps stopping; retrying");
            }
        }
        let started = ble::start(|ad| {
            if let Ok(mut ads) = ADS.lock() {
                ads.push(ad);
            }
            post(WM_BLE);
        });
        match started {
            Ok(w) => {
                // Not hearing the AirPods while deaf is not their being away:
                // the next broadcast is not the case being opened, and does
                // not end a hold. (At the first start there is nothing yet.)
                let now = Instant::now();
                if self.last_ad.is_some() {
                    self.last_ad = Some(now);
                }
                if self.hold.0.is_some() {
                    self.hold = DisconnectHold(Some(now));
                }
                self.watcher = Some((w, now));
            }
            Err(e) => {
                if !self.watcher_failed {
                    log(format!("BLE watcher did not start ({}); retrying", e.message()));
                }
                self.watcher_failed = true;
            }
        }
    }

    fn rediscover(&mut self) {
        if let Ok(mut list) = self.audio.discover() {
            list.sort_by_key(|h| (!h.is_apple(), h.name.to_lowercase()));
            self.headsets = list;
            self.track_selected();
        }
    }

    fn refresh_status(&mut self) {
        let headset = self.selected().cloned();
        let status = match &headset {
            Some(h) => self.audio.status(h).unwrap_or(self.status),
            None => Status::default(),
        };
        let address = headset.as_ref().map(|h| h.address);
        let dropped = self.status.stereo && !status.stereo;
        // A pause from before a disconnect must not resume after a reconnect.
        if dropped {
            self.auto_pause.reset();
        }
        // The same headset losing its audio; not a switch to another headset,
        // and not a blip in the middle of connecting.
        let disconnected = dropped && self.status_for == address && self.pending.is_none();
        self.status = status;
        self.status_for = address;
        self.update_tip();
        if let Some(h) = headset.filter(|_| disconnected) {
            self.on_disconnected(&h.name);
        }
    }

    /// Audio went away: the buds were put in the case, went out of range, or
    /// were disconnected from the menu. The last broadcasts before the lid
    /// closed still hold the case's battery.
    fn on_disconnected(&self, name: &str) {
        log("audio disconnected");
        let battery = self.recent_battery();
        let in_case = battery.is_some_and(|b| b.charging_left && b.charging_right);
        let subtitle = match (self.zh, in_case) {
            (true, true) => "已断开 · 已放回充电盒",
            (true, false) => "已断开",
            (false, true) => "Disconnected · in the case",
            (false, false) => "Disconnected",
        };
        let text = if self.zh { format!("{name} 已断开") } else { format!("{name} disconnected") };
        let rings = battery.map(|b| rings(&b, self.one_out_settled())).unwrap_or_default();
        let card = Content { title: name.to_string(), subtitle: subtitle.to_string(), rings };
        self.notify(&card, "QuickPods", &text);
    }

    /// Only a reading from around now: an older one may be from before the
    /// buds left (or went back into) the case.
    fn recent_battery(&self) -> Option<Battery> {
        self.battery.filter(|(_, seen)| seen.elapsed() <= CARD_BATTERY_AGE).map(|(b, _)| b)
    }

    /// The tray icon, menu and shortcut: connects or disconnects.
    fn toggle(&mut self) {
        self.start(None);
    }

    /// With a broadcast address, only connect that device, and stay silent
    /// on failure. Without one, toggle the selected device manually.
    fn start(&mut self, appeared: Option<u64>) {
        let automatic = appeared.is_some();
        if self.pending.is_some() {
            return;
        }
        self.rediscover();
        let Some(headset) = self.selected().cloned() else {
            if !automatic {
                let (title, text) = (self.t("未找到耳机", "No headset found"), self.t("请先在 Windows 蓝牙设置里配对 AirPods。", "Pair your AirPods in Windows Bluetooth settings first."));
                self.balloon(title, text);
            }
            return;
        };
        let address = headset.address;
        if appeared.is_some_and(|source| source != address) {
            return;
        }
        let job = if self.audio.status(&headset).map(|s| s.stereo).unwrap_or(false) {
            if automatic {
                return;
            }
            Job::Disconnect(headset)
        } else {
            Job::Connect(headset)
        };
        // Connecting by hand ends a hold; disconnecting by hand starts one
        // once it has worked (on_op_done).
        let manual_connect = matches!(job, Job::Connect(_)) && !automatic;
        if worker().send(job).is_ok() {
            if manual_connect {
                self.hold = DisconnectHold::default();
            }
            self.pending = Some(Pending { address, automatic });
            self.update_tip();
        }
    }

    fn on_op_done(&mut self) {
        let Some(pending) = self.pending.take() else { return };
        let result = OP_RESULT.lock().ok().and_then(|mut r| r.take());
        // Results are already logged by the worker. Never attach an old
        // operation's card or disconnect hold to the newly selected device.
        if !pending.matches(self.selected().map(|h| h.address)) {
            self.refresh_status();
            return;
        }
        let name = self.selected().map(|h| h.name.clone()).unwrap_or_default();
        match result {
            Some(OpResult::Connected(took)) => {
                let secs = took.as_secs_f32();
                let (subtitle, text) = if self.zh {
                    (format!("已连接 · 用时 {secs:.1} 秒"), format!("{name} 已连接（{secs:.1} 秒）"))
                } else {
                    (format!("Connected · {secs:.1} s"), format!("{name} connected ({secs:.1} s)"))
                };
                let rings = self.recent_battery().map(|b| rings(&b, self.one_out_settled())).unwrap_or_default();
                let card = Content { title: name.clone(), subtitle, rings };
                self.notify(&card, "QuickPods", &text);
            }
            Some(OpResult::ConnectFailed(_)) if pending.automatic => log("automatic connect failed; not shown"),
            Some(OpResult::ConnectFailed(why)) => {
                let title = self.t("连接失败", "Could not connect");
                self.balloon(title, &describe(why.as_ref(), self.zh));
            }
            Some(OpResult::DisconnectFailed(why)) => {
                let title = self.t("断开失败", "Could not disconnect");
                self.balloon(title, &why);
            }
            // Only a disconnect the user asked for comes here (auto-connect
            // never disconnects): keep auto-connect from taking them back.
            Some(OpResult::Disconnected) => {
                self.hold = DisconnectHold(Some(Instant::now()));
                log("auto-connect held until the AirPods are away or you connect");
            }
            None => {}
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
        let mut matched = false;
        let mut wear_change = None;
        let min_rssi = if self.status.stereo { MIN_RSSI_CONNECTED } else { MIN_RSSI };
        for ad in ads.into_iter().filter(|a| a.model == pid) {
            // Other people's AirPods of the same model are ignored.
            let ours = self.senders.accept(&ad);
            // The hold counts any broadcast of ours at the looser limit: worn
            // buds that were just disconnected often read below MIN_RSSI, and
            // their missing from `last_ad` is not their being away.
            if ours && ad.rssi >= MIN_RSSI_CONNECTED && self.hold.heard(ad.seen) {
                log("AirPods were away: auto-connect no longer held");
            }
            if !ours || ad.rssi < min_rssi {
                continue;
            }
            matched = true;
            if self.last_ad.is_none_or(|t| ad.seen.duration_since(t) > ABSENCE) {
                appeared = true;
            }
            self.last_ad = Some(ad.seen);
            self.battery = Some((ad.battery, ad.seen));
            let charging = (ad.battery.charging_left, ad.battery.charging_right);
            if self.charging_since.is_none_or(|(was, _)| was != charging) {
                self.charging_since = Some((charging, ad.seen));
            }
            if self.last_status != Some(ad.status) {
                log(format!(
                    "status {:02X}: in ear L {} R {}, rssi {}, {:?}",
                    ad.status, ad.wear.left, ad.wear.right, ad.rssi, ad.battery
                ));
                self.last_status = Some(ad.status);
            }
            if let Some(before) = self.wear.filter(|w| *w != ad.wear) {
                wear_change = Some((wear_change.map_or(before, |(first, _)| first), ad.wear));
            }
            self.wear = Some(ad.wear);
        }
        self.update_tip();
        // Changes that cancel out within one batch (A -> B -> A) are no change.
        if let Some((before, now)) = wear_change.filter(|(before, now)| before != now) {
            self.on_wear(before, now);
        }
        if let Some((battery, _)) = self.battery.filter(|_| matched) {
            self.check_battery(&battery, &headset.name);
        }
        if appeared {
            log(format!(
                "advertisement: {} appeared (auto-connect {}, held {}, busy {}, stereo {})",
                headset.name, self.settings.auto_connect, self.hold.0.is_some(), self.pending.is_some(), self.status.stereo
            ));
        }
        if appeared && self.settings.auto_connect && self.hold.0.is_none() && self.pending.is_none() && !self.status.stereo {
            self.start(Some(headset.address));
        }
    }

    /// Pauses and resumes playback as buds come out and go back in; the rules
    /// are in autopause.rs.
    fn on_wear(&mut self, before: Wear, now: Wear) {
        let (was, is) = (before.count(), now.count());
        log(format!("in ear: {was} -> {is} (stereo {}, auto-pause {})", self.status.stereo, self.settings.auto_pause));
        if !self.settings.auto_pause || !self.status.stereo {
            self.auto_pause.reset();
            return;
        }
        if let Some(request) = self.auto_pause.on_wear(was, is, Instant::now()) {
            media::send(request);
        }
    }

    /// Drops what was learned from the previous headset's broadcasts, and a
    /// hold on auto-connect, which was about that headset.
    fn track_selected(&mut self) {
        let selected = self.selected().map(|h| h.address);
        if self.tracked == selected {
            return;
        }
        self.tracked = selected;
        // A failed status read may reuse a sample only for the same device.
        self.status = Status::default();
        self.status_for = None;
        self.battery = None;
        self.last_ad = None;
        self.hold = DisconnectHold::default();
        self.last_status = None;
        self.wear = None;
        self.low = LowBattery::default();
        self.senders.clear();
        self.charging_since = None;
        self.auto_pause.reset();
    }

    /// One notification at each of LOW_LEVELS as a bud that is not charging
    /// runs down; armed again once it is back above LOW_REARM.
    fn check_battery(&mut self, battery: &Battery, name: &str) {
        if !self.settings.low_battery || !self.status.stereo {
            return;
        }
        let Some(level) = self.low.check(battery, Instant::now()) else { return };
        log(format!("low battery: {level} %"));
        let title = self.t("AirPods 电量低", "AirPods battery low");
        let text = if self.zh { format!("{name} 剩余 {level}%") } else { format!("{name}: {level}% left") };
        let subtitle = if self.zh { format!("电量低 · 剩余 {level}%") } else { format!("Battery low · {level}% left") };
        let card = Content { title: name.to_string(), subtitle, rings: rings(battery, self.one_out_settled()) };
        self.notify(&card, title, &text);
    }

    /// Whether "one bud charging, the other not" has held long enough to mean
    /// one bud is out. Taking both out of the case reads like that for several
    /// seconds, because the case reports the second bud late.
    fn one_out_settled(&self) -> bool {
        self.charging_since.is_some_and(|(_, since)| since.elapsed() >= ONE_OUT_SETTLE)
    }

    /// The animated card from the tray icon; Windows' own notification when the
    /// user chose it or the card should not or cannot be shown (Focus, full
    /// screen, no compositor).
    fn notify(&self, card: &Content, title: &str, text: &str) {
        if !self.settings.system_notify && popup::can_show() {
            match popup::show(self.hwnd, card, &self.spoken(card)) {
                Ok(()) => return,
                Err(e) => log(format!("card failed: {}", e.message())),
            }
        }
        self.balloon(title, text);
    }

    /// The card in words, for screen readers: "AirPods Pro, Connected, 3.2 s,
    /// case 54%, AirPods 76%, charging".
    fn spoken(&self, card: &Content) -> String {
        let comma = self.t("，", ", ");
        let mut parts = vec![card.title.clone(), card.subtitle.replace(" · ", comma)];
        for ring in &card.rings {
            let what = match ring.glyph {
                Glyph::Pair => self.t("耳机", "AirPods"),
                Glyph::Case => self.t("充电盒", "case"),
                Glyph::Left => self.t("左耳", "left"),
                Glyph::Right => self.t("右耳", "right"),
            };
            parts.push(format!("{what} {}%", ring.level));
            if ring.charging {
                parts.push(self.t("正在充电", "charging").to_string());
            }
        }
        parts.join(comma)
    }

    fn build_menu(&mut self) -> Option<Menu> {
        self.rediscover();
        self.refresh_status();
        unsafe {
            let menu = CreatePopupMenu().ok()?;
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
            let toggle = if self.pending.is_some() {
                self.t("正在处理…", "Working…")
            } else if self.status.stereo {
                self.t("断开", "Disconnect")
            } else {
                self.t("连接", "Connect")
            };
            let grayed = if self.pending.is_some() || self.headsets.is_empty() { MF_GRAYED } else { MF_ENABLED };
            // The shortcut, right-aligned after a tab.
            let toggle = match self.settings.hotkey.filter(|_| self.hotkey_ok) {
                Some(key) => format!("{toggle}\t{key}"),
                None => toggle.to_string(),
            };
            let _ = AppendMenuW(menu, MF_STRING | grayed, ID_TOGGLE, &HSTRING::from(toggle));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, ID_SETTINGS, &HSTRING::from(self.t("设置…", "Settings…")));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, ID_EXIT, &HSTRING::from(self.t("退出", "Exit")));
            Some(Menu { handle: menu, devices: self.headsets.iter().map(|h| h.address).collect() })
        }
    }

    /// Moves the default microphone off the headset while a listed game runs
    /// (gamemic.rs); with the feature off, puts back anything still switched.
    fn update_game_mic(&mut self) {
        let s = &self.settings;
        self.game_mic.update(&mut self.audio, s.game_mic, &s.game_apps, s.game_mic_device.as_deref());
    }

    /// Registers the connect / disconnect shortcut, or removes it when off.
    fn apply_hotkey(&mut self) {
        hotkey::unregister(self.hwnd, HOTKEY_ID);
        self.hotkey_ok = false;
        let Some(key) = self.settings.hotkey else { return };
        self.hotkey_ok = key.register(self.hwnd, HOTKEY_ID);
        if !self.hotkey_ok {
            log(format!("hotkey {key} is taken"));
            let text = if self.zh {
                format!("快捷键 {key} 已被其他程序占用，可以在设置里换一个。")
            } else {
                format!("The shortcut {key} is taken by another program; pick another in Settings.")
            };
            self.balloon("QuickPods", &text);
        }
    }

    /// A change made in the settings window.
    fn on_setting(&mut self, id: usize, value: isize) {
        let on = value != 0;
        match id {
            SET_AUTO_CONNECT => self.settings.auto_connect = on,
            SET_AUTO_PAUSE => {
                self.settings.auto_pause = on;
                self.auto_pause.reset();
            }
            SET_LOW_BATTERY => self.settings.low_battery = on,
            SET_SYSTEM_NOTIFY => self.settings.system_notify = on,
            SET_GAME_MIC => {
                self.settings.game_mic = on;
                self.update_game_mic();
            }
            SET_GAME_APPS => match settings_window::take_text(id) {
                Some(text) => {
                    self.settings.game_apps = gamemic::parse_apps(&text);
                    self.update_game_mic();
                }
                None => return,
            },
            SET_GAME_MIC_DEVICE => match settings_window::take_text(id) {
                Some(id) => {
                    self.settings.game_mic_device = Some(id).filter(|id| !id.is_empty());
                    self.update_game_mic();
                }
                None => return,
            },
            SET_AUTOSTART => return autostart::set_enabled(on),
            SET_START_MENU => {
                self.settings.start_menu = on;
                autostart::set_start_menu(on);
            }
            SET_HOTKEY => {
                self.settings.hotkey = Hotkey::from_control(value as u16);
                self.apply_hotkey();
            }
            SET_LANGUAGE => {
                self.settings.language = settings_window::LANGUAGES.get(value as usize).copied().unwrap_or(Language::System);
                self.zh = self.settings.language.is_chinese();
                self.update_tip();
            }
            _ => return,
        }
        self.settings.save();
    }

    /// A tray menu choice; `devices` are the headsets the menu listed, which
    /// may no longer match self.headsets after the menu was open a while.
    fn on_command(&mut self, cmd: usize, devices: &[u64]) {
        match cmd {
            ID_TOGGLE => self.toggle(),
            ID_SETTINGS => settings_window::open(
                self.hwnd,
                settings_window::Values {
                    auto_connect: self.settings.auto_connect,
                    auto_pause: self.settings.auto_pause,
                    low_battery: self.settings.low_battery,
                    system_notify: self.settings.system_notify,
                    autostart: autostart::enabled(),
                    start_menu: self.settings.start_menu,
                    language: self.settings.language,
                    hotkey: self.settings.hotkey,
                    game_mic: self.settings.game_mic,
                    game_apps: self.settings.game_apps.join("; "),
                    microphones: self
                        .audio
                        .microphones()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|m| !m.bluetooth)
                        .map(|m| (m.id, m.name))
                        .collect(),
                    game_mic_device: self.settings.game_mic_device.clone(),
                },
            ),
            // Quit here rather than in WM_DESTROY: this runs with APP borrowed,
            // so the WM_DESTROY that DestroyWindow sends finds APP borrowed and
            // goes to DefWindowProc, and the process would stay alive.
            ID_EXIT => unsafe {
                self.remove_icon();
                let _ = DestroyWindow(self.hwnd);
                PostQuitMessage(0);
            },
            c if c >= ID_DEVICE_BASE && c < ID_DEVICE_BASE + devices.len() => {
                let address = devices[c - ID_DEVICE_BASE];
                self.settings.device = Some(address);
                self.settings.save();
                // Picking the headset already in use keeps what is known about it.
                self.track_selected();
                self.refresh_status();
            }
            _ => {}
        }
    }

    fn status_line(&self) -> String {
        let state = if self.pending.is_some() {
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

/// The battery rings a card shows. Buds charge only in the case, so: both
/// charging means both are in the case (the case and the pair); one charging
/// means the other is out (that bud), once that has `settled`; neither means
/// both are out (the pair, at the lower of the two levels).
fn rings(b: &Battery, settled: bool) -> Vec<Ring> {
    let ring = |glyph, level, charging| Ring { glyph, level, charging };
    match (b.left, b.right) {
        (Some(l), Some(r)) => match (b.charging_left, b.charging_right) {
            (true, true) => {
                let case = b.case.map(|c| ring(Glyph::Case, c, b.charging_case));
                case.into_iter().chain([ring(Glyph::Pair, l.min(r), true)]).collect()
            }
            (true, false) if settled => vec![ring(Glyph::Right, r, false)],
            (false, true) if settled => vec![ring(Glyph::Left, l, false)],
            _ => vec![ring(Glyph::Pair, l.min(r), false)],
        },
        (Some(l), None) => vec![ring(Glyph::Left, l, b.charging_left)],
        (None, Some(r)) => vec![ring(Glyph::Right, r, b.charging_right)],
        (None, None) => Vec::new(),
    }
}

/// Why a connect failed; None is Windows audio not being available.
fn describe(e: Option<&ConnectError>, zh: bool) -> String {
    let secs = CONNECT_TIMEOUT.as_secs();
    match (e, zh) {
        (None, true) => "Windows 音频不可用。".into(),
        (None, false) => "Windows audio is not available.".into(),
        (Some(ConnectError::NotSupported), true) => "蓝牙音频驱动没有接受连接请求。".into(),
        (Some(ConnectError::NotSupported), false) => "The Bluetooth audio driver did not accept the connect request.".into(),
        (Some(ConnectError::Timeout), true) => format!("{secs} 秒内没有声音。AirPods 是否已从充电盒中取出，并且就在附近？"),
        (Some(ConnectError::Timeout), false) => format!("No audio within {secs} s. Are the AirPods out of the case and nearby?"),
        // Windows' own message, already in the display language.
        (Some(ConnectError::Windows(e)), _) => e.message().to_string(),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn battery(left: Option<u8>, right: Option<u8>, case: Option<u8>, charging: (bool, bool)) -> Battery {
        Battery { left, right, case, charging_left: charging.0, charging_right: charging.1, charging_case: false }
    }

    fn rings_of(b: &Battery) -> Vec<Ring> {
        rings(b, true)
    }

    fn ring(glyph: Glyph, level: u8, charging: bool) -> Ring {
        Ring { glyph, level, charging }
    }

    #[test]
    fn charging_bud_does_not_mask_or_rearm_the_other_bud() {
        let mut low = LowBattery::default();
        let now = Instant::now();
        let single = battery(Some(80), Some(20), None, (true, false));
        assert_eq!(low.check(&single, now), Some(20));
        let later = now + LOW_COOLDOWN + Duration::from_secs(1);
        assert_eq!(low.check(&single, later), None);
        assert_eq!(low.check(&battery(Some(80), Some(10), None, (true, false)), later), Some(10));
        assert_eq!(low.check(&battery(Some(20), Some(10), None, (false, true)), later), Some(20));
    }

    #[test]
    fn simultaneous_alerts_merge_and_rearm_only_after_recharge_and_cooldown() {
        let mut low = LowBattery::default();
        let now = Instant::now();
        let both = battery(Some(20), Some(10), None, (false, false));
        let charged = battery(Some(80), None, None, (true, false));
        assert_eq!(low.check(&both, now), Some(10));
        assert_eq!(low.check(&charged, now), None);
        assert_eq!(low.check(&both, now), None);
        let later = now + LOW_COOLDOWN + Duration::from_secs(1);
        assert_eq!(low.check(&charged, later), None);
        assert_eq!(low.check(&both, later), Some(20));
    }

    #[test]
    fn first_broadcast_after_disconnect_respects_hold() {
        let queued = Instant::now();
        let now = queued + Duration::from_secs(90);
        let mut hold = DisconnectHold(Some(now));
        assert!(!hold.heard(queued));
        assert!(!hold.heard(now + Duration::from_secs(1)));
        assert!(!hold.heard(now + Duration::from_secs(61)));
        assert!(hold.heard(now + Duration::from_secs(122)));
        assert!(hold.0.is_none());
    }

    #[test]
    fn completion_belongs_to_the_original_device() {
        let pending = Pending { address: 1, automatic: false };
        assert!(pending.matches(Some(1)));
        assert!(!pending.matches(Some(2)));
        assert!(!pending.matches(None));
    }

    #[test]
    fn both_out_shows_the_pair_at_the_lower_level() {
        assert_eq!(rings_of(&battery(Some(80), Some(70), None, (false, false))), [ring(Glyph::Pair, 70, false)]);
    }

    #[test]
    fn both_in_the_case_shows_case_and_pair() {
        assert_eq!(
            rings_of(&battery(Some(80), Some(70), Some(50), (true, true))),
            [ring(Glyph::Case, 50, false), ring(Glyph::Pair, 70, true)]
        );
        // No case reading: just the pair.
        assert_eq!(rings_of(&battery(Some(80), Some(70), None, (true, true))), [ring(Glyph::Pair, 70, true)]);
    }

    #[test]
    fn one_out_shows_that_bud() {
        assert_eq!(rings_of(&battery(Some(80), Some(70), Some(50), (true, false))), [ring(Glyph::Right, 70, false)]);
        assert_eq!(rings_of(&battery(Some(80), Some(70), Some(50), (false, true))), [ring(Glyph::Left, 80, false)]);
    }

    #[test]
    fn one_out_not_settled_shows_the_pair() {
        assert_eq!(rings(&battery(Some(80), Some(70), Some(50), (true, false)), false), [ring(Glyph::Pair, 70, false)]);
    }

    #[test]
    fn missing_levels() {
        assert_eq!(rings_of(&battery(Some(40), None, None, (false, false))), [ring(Glyph::Left, 40, false)]);
        assert_eq!(rings_of(&battery(None, Some(40), None, (false, true))), [ring(Glyph::Right, 40, true)]);
        assert!(rings_of(&battery(None, None, Some(90), (false, false))).is_empty());
    }
}
