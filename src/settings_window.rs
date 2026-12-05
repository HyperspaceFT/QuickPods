//! The settings window, opened from the tray menu. Plain Win32 controls keep
//! it small. Every change applies at once (there is no OK / Cancel): the
//! window posts it to the tray window, which owns the settings and saves them.
//! It follows Windows' app light / dark mode, also while open.

use std::cell::{Cell, RefCell};
use std::sync::Mutex;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    COLOR_GRAYTEXT, COLOR_WINDOW, COLOR_WINDOWTEXT, CreateFontIndirectW, CreateSolidBrush, DSTINVERT, DT_CALCRECT,
    DT_NOPREFIX, DT_WORDBREAK, DeleteObject, DrawTextW, FillRect, GetDC, GetMonitorInfoW, GetSysColor, GetSysColorBrush,
    HBRUSH, HDC, HFONT, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, PatBlt, RDW_ALLCHILDREN,
    RDW_ERASE, RDW_FRAME, RDW_INVALIDATE, ROP_CODE, RedrawWindow, ReleaseDC, SelectObject, SetBkColor, SetTextColor,
};
use windows::Win32::Foundation::COLORREF;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows::Win32::UI::Controls::{ICC_HOTKEY_CLASS, INITCOMMONCONTROLSEX, InitCommonControlsEx, SetWindowTheme};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow, SystemParametersInfoForDpi};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

use crate::hotkey::Hotkey;
use crate::settings::Language;

/// Posted to the tray window when a setting changes: WPARAM is one of the
/// SET_* ids, LPARAM the new value (0 / 1, the LANGUAGES index for the
/// language, the hotkey control's word for the shortcut, 0 for none).
pub const WM_SETTING: u32 = WM_APP + 10;
pub const SET_AUTO_CONNECT: usize = 101;
pub const SET_AUTO_PAUSE: usize = 102;
pub const SET_LOW_BATTERY: usize = 103;
pub const SET_AUTOSTART: usize = 104;
pub const SET_LANGUAGE: usize = 105;
const ID_LOG_FOLDER: usize = 106;
/// The grey notes' control id, so painting can tell them apart without WINDOW.
const ID_NOTE: usize = 200;
pub const SET_HOTKEY: usize = 107;
pub const SET_SYSTEM_NOTIFY: usize = 108;
pub const SET_GAME_MIC: usize = 109;
/// Text settings: LPARAM is 0 and the text waits in TEXTS (take_text).
pub const SET_GAME_APPS: usize = 110;
pub const SET_GAME_MIC_DEVICE: usize = 111;
pub const SET_START_MENU: usize = 112;

/// Text values on their way to the tray window: a posted message carries only
/// a number, and a pointer in it would trust whoever posts the message.
static TEXTS: Mutex<Vec<(usize, String)>> = Mutex::new(Vec::new());

/// The latest text sent for setting `id`, if any.
pub fn take_text(id: usize) -> Option<String> {
    let mut texts = TEXTS.lock().ok()?;
    let latest = texts.iter().rposition(|(i, _)| *i == id).map(|at| texts[at].1.clone());
    texts.retain(|(i, _)| *i != id);
    latest
}

fn send_text(tray: HWND, id: usize, text: String) {
    if let Ok(mut texts) = TEXTS.lock() {
        texts.push((id, text));
    }
    unsafe {
        let _ = PostMessageW(Some(tray), WM_SETTING, WPARAM(id), LPARAM(0));
    }
}

/// The hotkey control's messages (commctrl.h).
const HKM_SETHOTKEY: u32 = WM_USER + 1;
const HKM_GETHOTKEY: u32 = WM_USER + 2;
const HKM_SETRULES: u32 = WM_USER + 3;
/// Rejected combinations (no modifier, Shift alone), and what they become.
const HKCOMB_NONE: usize = 0x01;
const HKCOMB_S: usize = 0x02;
const HOTKEYF_CONTROL_ALT: isize = 0x02 | 0x04;
const EN_CHANGE: u32 = 0x0300;

/// Language values in the combo box, in this order, and in WM_SETTING.
pub const LANGUAGES: [Language; 3] = [Language::System, Language::Chinese, Language::English];

/// Current values, to fill the window when it opens.
pub struct Values {
    pub auto_connect: bool,
    pub auto_pause: bool,
    pub low_battery: bool,
    pub system_notify: bool,
    pub autostart: bool,
    pub start_menu: bool,
    pub language: Language,
    pub hotkey: Option<Hotkey>,
    pub game_mic: bool,
    /// As shown in the box: "cs2.exe; ...".
    pub game_apps: String,
    /// Microphones that can stand in for a headset's (id, name).
    pub microphones: Vec<(String, String)>,
    /// The one chosen; None is automatic.
    pub game_mic_device: Option<String>,
}

#[derive(Clone, Copy)]
enum Item {
    Header(&'static str, &'static str),
    Check(usize, &'static str, &'static str),
    /// Two short checkboxes side by side.
    CheckPair(usize, &'static str, &'static str, usize, &'static str, &'static str),
    /// Grey explanation under the checkbox above it.
    Note(&'static str, &'static str),
    Language,
    /// Label and hotkey control for the connect / disconnect shortcut.
    Hotkey,
    /// Label and box for the programs that count as games.
    GameApps,
    /// Label and list for the microphone used in games.
    GameMic,
    Footer,
}

const ITEMS: &[Item] = &[
    Item::Header("连接", "Connection"),
    Item::Check(SET_AUTO_CONNECT, "打开充电盒时自动连接", "Connect when the case opens"),
    Item::Note(
        "AirPods 离开 15 秒后再次出现时自动连接，正在给手机用的也会被连过来。手动断开后，要等它们离开一分钟再回来。",
        "Connects when the AirPods show up after 15 s away, even from a phone. After you disconnect, waits until they were away a minute.",
    ),
    Item::Header("播放", "Playback"),
    Item::Check(SET_AUTO_PAUSE, "摘下耳机时暂停播放（实验性）", "Pause when an AirPod is removed (experimental)"),
    Item::Note("戴回去后继续播放；两只都摘下时只暂停。AirPods 只及时报告正在广播的那一只，另一只常常延迟几十秒或检测不到。", "Resumes when it goes back; taking both out only pauses. Only the bud that is broadcasting reports promptly; the other is often late or missed."),
    Item::Header("游戏", "Games"),
    Item::Check(SET_GAME_MIC, "玩游戏时改用电脑的麦克风", "Use the computer's microphone in games"),
    Item::Note(
        "蓝牙耳机开麦会切到单声道的免提。下面的程序运行时临时改用电脑的麦克风，耳机保持立体声，退出后换回来。多个程序用分号隔开。",
        "A Bluetooth headset's microphone makes it mono. While a program below runs, the computer's is used instead; separate programs with semicolons.",
    ),
    Item::GameApps,
    Item::GameMic,
    Item::Header("通知", "Notifications"),
    Item::Check(SET_SYSTEM_NOTIFY, "使用 Windows 自带通知", "Use Windows notifications"),
    Item::Note("不弹出托盘旁的动画卡片，改用系统通知（会留在通知中心里）。", "Windows' own notifications, kept in the notification center."),
    Item::Check(SET_LOW_BATTERY, "低电量提醒", "Low battery alerts"),
    Item::Note("耳机电量降到 20% 和 10% 时各提醒一次。", "One alert each at 20 % and 10 %."),
    Item::Header("快捷键", "Shortcut"),
    Item::Hotkey,
    Item::Note(
        "在任何程序里按下都能连接或断开。点一下输入框，再按新的组合键即可更改；按退格键清除就关闭快捷键。",
        "Connects or disconnects from any app. Click the box and press a new combination to change it; Backspace turns it off.",
    ),
    Item::Header("通用", "General"),
    Item::CheckPair(SET_AUTOSTART, "开机启动", "Start with Windows", SET_START_MENU, "在开始菜单中显示", "Show in the Start menu"),
    Item::Language,
    Item::Footer,
];

/// Client width and margins in DIPs.
const WIDTH: i32 = 480;
const MARGIN: i32 = 20;
/// Notes line up with the checkbox text, not the box.
const NOTE_INDENT: i32 = 22;

const STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_OVERLAPPED.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0);

static HWND_SETTINGS: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    static WINDOW: RefCell<Option<Window>> = const { RefCell::new(None) };
    /// Outside WINDOW, so painting messages that arrive while it is borrowed
    /// (e.g. during apply_theme) still get the right colors.
    static PALETTE: Cell<Palette> = const { Cell::new(Palette::LIGHT_PLACEHOLDER) };
}

/// Window colors for the current light / dark mode.
#[derive(Clone, Copy)]
struct Palette {
    dark: bool,
    background: COLORREF,
    text: COLORREF,
    note: COLORREF,
    /// Background brush, owned by the window (deleted when replaced).
    brush: HBRUSH,
}

impl Palette {
    /// Before the window has set up its colors; system colors are read then.
    const LIGHT_PLACEHOLDER: Palette =
        Palette { dark: false, background: COLORREF(0xFFFFFF), text: COLORREF(0), note: COLORREF(0x6D6D6D), brush: HBRUSH(std::ptr::null_mut()) };

    fn current() -> Palette {
        unsafe {
            let (dark, background, text, note) = if apps_use_dark_mode() {
                // Windows 11's dark window background and text.
                (true, COLORREF(0x202020), COLORREF(0xFFFFFF), COLORREF(0xA0A0A0))
            } else {
                (false, COLORREF(GetSysColor(COLOR_WINDOW)), COLORREF(GetSysColor(COLOR_WINDOWTEXT)), COLORREF(GetSysColor(COLOR_GRAYTEXT)))
            };
            Palette { dark, background, text, note, brush: CreateSolidBrush(background) }
        }
    }
}

/// Windows' "app mode" is dark. Not under high contrast, whose system colors
/// the light palette already uses.
fn apps_use_dark_mode() -> bool {
    unsafe {
        let mut contrast = HIGHCONTRASTW { cbSize: size_of::<HIGHCONTRASTW>() as u32, ..Default::default() };
        let read = SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            contrast.cbSize,
            Some(&mut contrast as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        if read.is_ok() && contrast.dwFlags.contains(HCF_HIGHCONTRASTON) {
            return false;
        }
        let (mut value, mut size) = (1u32, 4u32);
        let found = RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut _),
            Some(&mut size),
        );
        found.is_ok() && value == 0
    }
}

struct Window {
    hwnd: HWND,
    tray: HWND,
    zh: bool,
    language: Language,
    dpi: u32,
    font: HFONT,
    bold: HFONT,
    /// One control per item; the language row and footer also have a second one.
    controls: Vec<(Item, HWND, Option<HWND>)>,
    /// What the game microphone list offers after "automatic" (id, name),
    /// and what is chosen.
    microphones: Vec<(String, String)>,
    game_mic_device: Option<String>,
}

/// Opens the window, or brings it forward when it is already open.
pub fn open(tray: HWND, values: Values) {
    unsafe {
        let existing = HWND_SETTINGS.load(Ordering::SeqCst);
        if existing != 0 {
            let hwnd = HWND(existing as *mut _);
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
            return;
        }
        let Ok(instance) = GetModuleHandleW(None) else { return };
        let common = INITCOMMONCONTROLSEX { dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32, dwICC: ICC_HOTKEY_CLASS };
        let _ = InitCommonControlsEx(&common);
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hIcon: LoadIconW(Some(instance.into()), PCWSTR(1 as *const u16)).unwrap_or_default(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            lpszClassName: w!("QuickPodsSettings"),
            ..Default::default()
        };
        RegisterClassW(&class); // fails harmlessly when already registered
        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("QuickPodsSettings"),
            w!("QuickPods"),
            STYLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            100,
            100,
            None,
            None,
            Some(instance.into()),
            None,
        ) else {
            return;
        };
        HWND_SETTINGS.store(hwnd.0 as isize, Ordering::SeqCst);

        let child = |class: PCWSTR, style: u32, id: usize| {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                PCWSTR::null(),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
                0,
                0,
                0,
                0,
                Some(hwnd),
                Some(HMENU(id as *mut _)),
                Some(instance.into()),
                None,
            )
            .unwrap_or_default()
        };
        const SS_NOPREFIX: u32 = 0x80;
        let mut controls = Vec::new();
        for &item in ITEMS {
            let (first, second) = match item {
                Item::Header(..) => (child(w!("STATIC"), SS_NOPREFIX, 0), None),
                Item::Note(..) => (child(w!("STATIC"), SS_NOPREFIX, ID_NOTE), None),
                Item::Check(id, ..) => (child(w!("BUTTON"), BS_AUTOCHECKBOX as u32 | WS_TABSTOP.0, id), None),
                Item::CheckPair(a, _, _, b, _, _) => (
                    child(w!("BUTTON"), BS_AUTOCHECKBOX as u32 | WS_TABSTOP.0, a),
                    Some(child(w!("BUTTON"), BS_AUTOCHECKBOX as u32 | WS_TABSTOP.0, b)),
                ),
                Item::Language => (
                    child(w!("STATIC"), SS_NOPREFIX, 0),
                    Some(child(w!("COMBOBOX"), CBS_DROPDOWNLIST as u32 | WS_VSCROLL.0 | WS_TABSTOP.0, SET_LANGUAGE)),
                ),
                Item::Hotkey => (
                    child(w!("STATIC"), SS_NOPREFIX, 0),
                    Some(child(w!("msctls_hotkey32"), WS_BORDER.0 | WS_TABSTOP.0, SET_HOTKEY)),
                ),
                Item::GameApps => {
                    const ES_AUTOHSCROLL: u32 = 0x80;
                    // The label first: screen readers name a box after the label before it.
                    let label = child(w!("STATIC"), SS_NOPREFIX, 0);
                    let edit = child(w!("EDIT"), ES_AUTOHSCROLL | WS_BORDER.0 | WS_TABSTOP.0, SET_GAME_APPS);
                    // Set before WINDOW exists, so the EN_CHANGE it causes is not sent on.
                    let _ = SetWindowTextW(edit, &HSTRING::from(values.game_apps.as_str()));
                    (label, Some(edit))
                }
                Item::GameMic => (
                    child(w!("STATIC"), SS_NOPREFIX, 0),
                    Some(child(w!("COMBOBOX"), CBS_DROPDOWNLIST as u32 | WS_VSCROLL.0 | WS_TABSTOP.0, SET_GAME_MIC_DEVICE)),
                ),
                Item::Footer => (
                    child(w!("STATIC"), SS_NOPREFIX, 0),
                    Some(child(w!("BUTTON"), BS_PUSHBUTTON as u32 | WS_TABSTOP.0, ID_LOG_FOLDER)),
                ),
            };
            let on = |id: usize| match id {
                SET_AUTO_CONNECT => values.auto_connect,
                SET_AUTO_PAUSE => values.auto_pause,
                SET_LOW_BATTERY => values.low_battery,
                SET_SYSTEM_NOTIFY => values.system_notify,
                SET_GAME_MIC => values.game_mic,
                SET_START_MENU => values.start_menu,
                _ => values.autostart,
            };
            let check = |button: HWND, id: usize| {
                SendMessageW(button, BM_SETCHECK, Some(WPARAM(on(id) as usize)), None);
            };
            match (item, second) {
                (Item::Check(id, ..), _) => check(first, id),
                (Item::CheckPair(a, _, _, b, _, _), Some(other)) => {
                    check(first, a);
                    check(other, b);
                }
                _ => {}
            }
            if let (Item::Hotkey, Some(control)) = (item, second) {
                let _ = SetWindowSubclass(control, Some(hotkey_proc), 1, 0);
                SendMessageW(control, HKM_SETRULES, Some(WPARAM(HKCOMB_NONE | HKCOMB_S)), Some(LPARAM(HOTKEYF_CONTROL_ALT)));
                let word = values.hotkey.map(Hotkey::to_control).unwrap_or(0);
                SendMessageW(control, HKM_SETHOTKEY, Some(WPARAM(word as usize)), None);
            }
            controls.push((item, first, second));
        }

        let mut window = Window {
            hwnd,
            tray,
            zh: values.language.is_chinese(),
            language: values.language,
            dpi: 0,
            font: HFONT::default(),
            bold: HFONT::default(),
            controls,
            microphones: values.microphones,
            game_mic_device: values.game_mic_device,
        };
        window.apply_theme();
        window.apply_texts();
        window.layout(None);
        window.center();
        WINDOW.with(|w| *w.borrow_mut() = Some(window));
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
}

/// Lets Tab, arrow keys and Esc work in the window; call from the message loop.
pub fn is_dialog_message(msg: &MSG) -> bool {
    let raw = HWND_SETTINGS.load(Ordering::SeqCst);
    raw != 0 && unsafe { IsDialogMessageW(HWND(raw as *mut _), msg) }.as_bool()
}

impl Window {
    fn t(&self, zh: &'static str, en: &'static str) -> &'static str {
        if self.zh { zh } else { en }
    }

    /// The second control of the first item that matches.
    fn second(&self, which: impl Fn(Item) -> bool) -> Option<HWND> {
        self.controls.iter().find_map(|&(item, _, second)| which(item).then_some(second).flatten())
    }

    fn apply_texts(&self) {
        unsafe {
            let _ = SetWindowTextW(self.hwnd, &HSTRING::from(self.t("QuickPods 设置", "QuickPods Settings")));
            for &(item, first, second) in &self.controls {
                let text = match item {
                    Item::Header(zh, en) | Item::Check(_, zh, en) | Item::CheckPair(_, zh, en, ..) | Item::Note(zh, en) => {
                        self.t(zh, en).to_string()
                    }
                    Item::Language => self.t("语言", "Language").to_string(),
                    Item::Hotkey => self.t("连接 / 断开", "Connect / disconnect").to_string(),
                    Item::GameApps => self.t("程序", "Programs").to_string(),
                    Item::GameMic => self.t("改用的麦克风", "Microphone").to_string(),
                    Item::Footer => format!("{} {}", self.t("版本", "Version"), env!("CARGO_PKG_VERSION")),
                };
                let _ = SetWindowTextW(first, &HSTRING::from(text));
                match (item, second) {
                    (Item::Language, Some(combo)) => {
                        SendMessageW(combo, CB_RESETCONTENT, None, None);
                        for label in [self.t("跟随系统", "Follow Windows"), "中文", "English"] {
                            let label = HSTRING::from(label);
                            SendMessageW(combo, CB_ADDSTRING, None, Some(LPARAM(label.as_ptr() as isize)));
                        }
                        let index = LANGUAGES.iter().position(|l| *l == self.language).unwrap_or(0);
                        SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(index)), None);
                    }
                    (Item::GameMic, Some(combo)) => {
                        SendMessageW(combo, CB_RESETCONTENT, None, None);
                        let mut labels = vec![self.t("自动（电脑自带的麦克风）", "Automatic (built-in microphone)").to_string()];
                        labels.extend(self.microphones.iter().map(|(_, name)| name.clone()));
                        // A chosen microphone that is not connected now stays chosen.
                        let mut index = 0;
                        if let Some(chosen) = &self.game_mic_device {
                            index = match self.microphones.iter().position(|(id, _)| id == chosen) {
                                Some(i) => i + 1,
                                None => {
                                    labels.push(self.t("已选的麦克风（未连接）", "Chosen microphone (not connected)").to_string());
                                    labels.len() - 1
                                }
                            };
                        }
                        for label in labels {
                            let label = HSTRING::from(label);
                            SendMessageW(combo, CB_ADDSTRING, None, Some(LPARAM(label.as_ptr() as isize)));
                        }
                        SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(index)), None);
                    }
                    (Item::CheckPair(_, _, _, _, zh, en), Some(other)) => {
                        let _ = SetWindowTextW(other, &HSTRING::from(self.t(zh, en)));
                    }
                    (Item::Footer, Some(button)) => {
                        let _ = SetWindowTextW(button, &HSTRING::from(self.t("打开日志文件夹", "Open log folder")));
                    }
                    _ => {}
                }
            }
        }
    }

    /// Colors, title bar and control themes for the current light / dark mode.
    fn apply_theme(&self) {
        let palette = Palette::current();
        let old = PALETTE.replace(palette);
        unsafe {
            if !old.brush.is_invalid() {
                let _ = DeleteObject(old.brush.into());
            }
            let dark = windows::core::BOOL::from(palette.dark);
            let _ = DwmSetWindowAttribute(self.hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, 4);
            // Windows' own dark variants of the controls; null goes back to the default theme.
            let (button, combo) = if palette.dark { (w!("DarkMode_Explorer"), w!("DarkMode_CFD")) } else { (PCWSTR::null(), PCWSTR::null()) };
            for &(item, first, second) in &self.controls {
                match (item, second) {
                    (Item::Check(..), _) => {
                        let _ = SetWindowTheme(first, button, PCWSTR::null());
                    }
                    (Item::CheckPair(..), Some(other)) => {
                        let _ = SetWindowTheme(first, button, PCWSTR::null());
                        let _ = SetWindowTheme(other, button, PCWSTR::null());
                    }
                    (Item::Footer, Some(push)) => {
                        let _ = SetWindowTheme(push, button, PCWSTR::null());
                    }
                    (Item::Language | Item::GameMic | Item::GameApps, Some(list)) => {
                        let _ = SetWindowTheme(list, combo, PCWSTR::null());
                    }
                    _ => {}
                }
            }
            let _ = RedrawWindow(Some(self.hwnd), None, None, RDW_ERASE | RDW_INVALIDATE | RDW_FRAME | RDW_ALLCHILDREN);
        }
    }

    /// Fonts for the window's DPI: the system message font, and a bold one for headers.
    fn update_fonts(&mut self) {
        unsafe {
            let mut metrics = NONCLIENTMETRICSW { cbSize: size_of::<NONCLIENTMETRICSW>() as u32, ..Default::default() };
            let _ = SystemParametersInfoForDpi(
                SPI_GETNONCLIENTMETRICS.0,
                metrics.cbSize,
                Some(&mut metrics as *mut _ as *mut _),
                0,
                self.dpi,
            );
            let mut bold = metrics.lfMessageFont;
            bold.lfWeight = 600;
            let (old_font, old_bold) = (self.font, self.bold);
            self.font = CreateFontIndirectW(&metrics.lfMessageFont);
            self.bold = CreateFontIndirectW(&bold);
            for font in [old_font, old_bold] {
                if !font.is_invalid() {
                    let _ = DeleteObject(font.into());
                }
            }
        }
    }

    /// Height in px of `text` wrapped to `width` px in the normal font.
    fn text_height(&self, hwnd: HWND, width: i32) -> i32 {
        unsafe {
            let len = GetWindowTextLengthW(hwnd);
            let mut buffer = vec![0u16; len as usize + 1];
            GetWindowTextW(hwnd, &mut buffer);
            buffer.truncate(len as usize);
            let dc: HDC = GetDC(Some(self.hwnd));
            let old = SelectObject(dc, self.font.into());
            let mut rect = RECT { left: 0, top: 0, right: width, bottom: 0 };
            DrawTextW(dc, &mut buffer, &mut rect, DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX);
            SelectObject(dc, old);
            ReleaseDC(Some(self.hwnd), dc);
            rect.bottom
        }
    }

    /// Positions every control for the current DPI and sizes the window to
    /// fit. `suggested` is the rectangle from WM_DPICHANGED.
    fn layout(&mut self, suggested: Option<RECT>) {
        unsafe {
            let dpi = GetDpiForWindow(self.hwnd).max(96);
            if dpi != self.dpi {
                self.dpi = dpi;
                self.update_fonts();
            }
            let px = |dip: i32| dip * dpi as i32 / 96;
            let (margin, width) = (px(MARGIN), px(WIDTH));
            let inner = width - 2 * margin;
            let place = |hwnd: HWND, x: i32, y: i32, w: i32, h: i32, font: HFONT| {
                let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
                SendMessageW(hwnd, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            };
            let mut y = px(14);
            for (index, &(item, first, second)) in self.controls.iter().enumerate() {
                match item {
                    Item::Header(..) => {
                        if index > 0 {
                            y += px(10);
                        }
                        place(first, margin, y, inner, px(20), self.bold);
                        y += px(26);
                    }
                    Item::Check(..) => {
                        place(first, margin, y, inner, px(22), self.font);
                        y += px(24);
                    }
                    Item::CheckPair(..) => {
                        place(first, margin, y, inner / 2, px(22), self.font);
                        if let Some(other) = second {
                            place(other, margin + inner / 2, y, inner - inner / 2, px(22), self.font);
                        }
                        y += px(24);
                    }
                    Item::Note(..) => {
                        let w = inner - px(NOTE_INDENT);
                        SendMessageW(first, WM_SETFONT, Some(WPARAM(self.font.0 as usize)), Some(LPARAM(0)));
                        let h = self.text_height(first, w);
                        place(first, margin + px(NOTE_INDENT), y, w, h, self.font);
                        y += h + px(6);
                    }
                    Item::Language => {
                        place(first, margin, y + px(4), px(90), px(20), self.font);
                        if let Some(combo) = second {
                            // A combo box's height includes its drop-down list.
                            place(combo, margin + px(96), y, px(180), px(160), self.font);
                        }
                        y += px(32);
                    }
                    Item::Hotkey => {
                        place(first, margin, y + px(4), px(150), px(20), self.font);
                        if let Some(control) = second {
                            place(control, margin + px(156), y, px(180), px(26), self.font);
                        }
                        y += px(32);
                    }
                    // Under the checkbox, lined up with its text like the notes.
                    Item::GameApps | Item::GameMic => {
                        let (x, label) = (margin + px(NOTE_INDENT), px(96));
                        place(first, x, y + px(4), label, px(20), self.font);
                        if let Some(control) = second {
                            let left = x + label + px(6);
                            let height = if matches!(item, Item::GameMic) { px(200) } else { px(24) };
                            place(control, left, y, margin + inner - left, height, self.font);
                        }
                        y += px(32);
                    }
                    Item::Footer => {
                        y += px(18);
                        place(first, margin, y + px(6), px(180), px(20), self.font);
                        if let Some(button) = second {
                            place(button, width - margin - px(150), y, px(150), px(30), self.font);
                        }
                        y += px(30);
                    }
                }
            }
            let mut frame = RECT { left: 0, top: 0, right: width, bottom: y + px(18) };
            let _ = AdjustWindowRectExForDpi(&mut frame, STYLE, false, WINDOW_EX_STYLE(0), dpi);
            let (w, h) = (frame.right - frame.left, frame.bottom - frame.top);
            match suggested {
                Some(r) => {
                    let _ = SetWindowPos(self.hwnd, None, r.left, r.top, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
                }
                None => {
                    let _ = SetWindowPos(self.hwnd, None, 0, 0, w, h, SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOMOVE);
                }
            }
        }
    }

    /// Centers the window on the monitor under the mouse pointer.
    fn center(&self) {
        unsafe {
            let mut cursor = POINT::default();
            let _ = GetCursorPos(&mut cursor);
            let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST), &mut info);
            let mut rect = RECT::default();
            let _ = GetWindowRect(self.hwnd, &mut rect);
            let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
            let work = info.rcWork;
            let (x, y) = (work.left + (work.right - work.left - w) / 2, work.top + (work.bottom - work.top - h) / 2);
            let _ = SetWindowPos(self.hwnd, None, x, y, 0, 0, SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSIZE);
        }
    }

    fn on_command(&mut self, id: usize, code: u32) {
        unsafe {
            match id {
                SET_GAME_APPS if code == EN_CHANGE => {
                    let Some(edit) = self.second(|item| matches!(item, Item::GameApps)) else { return };
                    let len = GetWindowTextLengthW(edit);
                    let mut buffer = vec![0u16; len as usize + 1];
                    let copied = GetWindowTextW(edit, &mut buffer);
                    send_text(self.tray, SET_GAME_APPS, String::from_utf16_lossy(&buffer[..copied.max(0) as usize]));
                }
                SET_GAME_MIC_DEVICE if code == CBN_SELCHANGE => {
                    let Some(combo) = self.second(|item| matches!(item, Item::GameMic)) else { return };
                    let index = SendMessageW(combo, CB_GETCURSEL, None, None).0;
                    // 0 is automatic; past the list is a chosen one that is not connected (unchanged).
                    let chosen = match index {
                        0 => None,
                        i => match self.microphones.get(i as usize - 1) {
                            Some((id, _)) => Some(id.clone()),
                            None => return,
                        },
                    };
                    self.game_mic_device = chosen.clone();
                    // Drops a "not connected" entry for the previous choice.
                    self.apply_texts();
                    send_text(self.tray, SET_GAME_MIC_DEVICE, chosen.unwrap_or_default());
                }
                SET_AUTO_CONNECT | SET_AUTO_PAUSE | SET_LOW_BATTERY | SET_SYSTEM_NOTIFY | SET_GAME_MIC | SET_AUTOSTART | SET_START_MENU
                    if code == BN_CLICKED =>
                {
                    let button = self.controls.iter().find_map(|&(item, first, second)| match item {
                        Item::Check(i, ..) if i == id => Some(first),
                        Item::CheckPair(a, ..) if a == id => Some(first),
                        Item::CheckPair(_, _, _, b, ..) if b == id => second,
                        _ => None,
                    });
                    let Some(button) = button else { return };
                    let on = SendMessageW(button, BM_GETCHECK, None, None).0 == 1;
                    let _ = PostMessageW(Some(self.tray), WM_SETTING, WPARAM(id), LPARAM(on as isize));
                }
                SET_LANGUAGE if code == CBN_SELCHANGE => {
                    let Some(combo) = self.controls.iter().find_map(|(item, _, second)| matches!(item, Item::Language).then_some(*second).flatten())
                    else {
                        return;
                    };
                    let index = SendMessageW(combo, CB_GETCURSEL, None, None).0;
                    let Some(&language) = LANGUAGES.get(index as usize) else { return };
                    self.language = language;
                    self.zh = language.is_chinese();
                    self.apply_texts();
                    self.layout(None);
                    let _ = PostMessageW(Some(self.tray), WM_SETTING, WPARAM(SET_LANGUAGE), LPARAM(index));
                }
                SET_HOTKEY if code == EN_CHANGE => {
                    let Some(control) = self.controls.iter().find_map(|(item, _, second)| matches!(item, Item::Hotkey).then_some(*second).flatten())
                    else {
                        return;
                    };
                    let word = SendMessageW(control, HKM_GETHOTKEY, None, None).0 as u16;
                    // Modifiers held without a key yet: the combination is still being typed.
                    if word & 0xFF == 0 && word != 0 {
                        return;
                    }
                    let _ = PostMessageW(Some(self.tray), WM_SETTING, WPARAM(SET_HOTKEY), LPARAM(word as isize));
                }
                ID_LOG_FOLDER if code == BN_CLICKED => {
                    if let Some(dir) = std::env::var_os("LOCALAPPDATA").map(|d| std::path::PathBuf::from(d).join("QuickPods")) {
                        let _ = std::fs::create_dir_all(&dir);
                        ShellExecuteW(Some(self.hwnd), w!("open"), &HSTRING::from(dir.as_os_str()), None, None, SW_SHOWNORMAL);
                    }
                }
                _ => {}
            }
        }
    }
}

/// The hotkey control paints white with black text whatever WM_CTLCOLOR*
/// returns, only through its own BeginPaint (not into a DC it is given), and
/// over its whole client area even when only part of it was invalid
/// (measured). In dark mode every paint is therefore made a whole-box one:
/// light background, the control's own paint, then the box turned into the
/// dark palette in place: inverted (black background, white text), then the
/// black lifted to the window background. Each pixel is inverted exactly once.
unsafe extern "system" fn hotkey_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, _: usize, _: usize) -> LRESULT {
    unsafe {
        let palette = PALETTE.get();
        if msg != WM_PAINT || !palette.dark || palette.brush.is_invalid() {
            return DefSubclassProc(hwnd, msg, wparam, lparam);
        }
        let mut rect = RECT::default();
        let _ = GetClientRect(hwnd, &mut rect);
        let _ = InvalidateRect(Some(hwnd), None, false);
        // The caret is drawn over the window; keep it off while the pixels change.
        let _ = HideCaret(Some(hwnd));
        let dc = GetDC(Some(hwnd));
        FillRect(dc, &rect, GetSysColorBrush(COLOR_WINDOW));
        let result = DefSubclassProc(hwnd, msg, wparam, lparam);
        let old_brush = SelectObject(dc, palette.brush.into());
        let _ = PatBlt(dc, 0, 0, rect.right, rect.bottom, DSTINVERT);
        const DEST_OR_PATTERN: ROP_CODE = ROP_CODE(0x00FA0089);
        let _ = PatBlt(dc, 0, 0, rect.right, rect.bottom, DEST_OR_PATTERN);
        SelectObject(dc, old_brush);
        ReleaseDC(Some(hwnd), dc);
        let _ = ShowCaret(Some(hwnd));
        result
    }
}

fn with_window<R>(f: impl FnOnce(&mut Window) -> R) -> Option<R> {
    WINDOW.with(|cell| cell.try_borrow_mut().ok().and_then(|mut w| w.as_mut().map(f)))
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_COMMAND => {
                let (id, code) = (wparam.0 & 0xFFFF, (wparam.0 >> 16) as u32 & 0xFFFF);
                if id == IDCANCEL.0 as usize {
                    // Esc, through IsDialogMessage.
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                } else {
                    with_window(|w| w.on_command(id, code));
                }
                return LRESULT(0);
            }
            // Labels, checkboxes, the hotkey and program boxes, and the lists.
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
                let dc = HDC(wparam.0 as *mut _);
                let control = HWND(lparam.0 as *mut _);
                let palette = PALETTE.get();
                let note = msg == WM_CTLCOLORSTATIC && GetDlgCtrlID(control) == ID_NOTE as i32;
                SetTextColor(dc, if note { palette.note } else { palette.text });
                SetBkColor(dc, palette.background);
                let brush = if palette.brush.is_invalid() { GetSysColorBrush(COLOR_WINDOW) } else { palette.brush };
                return LRESULT(brush.0 as isize);
            }
            WM_ERASEBKGND => {
                let palette = PALETTE.get();
                if !palette.brush.is_invalid() {
                    let mut rect = RECT::default();
                    let _ = GetClientRect(hwnd, &mut rect);
                    FillRect(HDC(wparam.0 as *mut _), &rect, palette.brush);
                    return LRESULT(1);
                }
            }
            // The light / dark switch in Windows' settings (a string in LPARAM, WPARAM 0).
            WM_SETTINGCHANGE
                if wparam.0 == 0 && lparam.0 != 0 && PCWSTR(lparam.0 as *const u16).to_string().is_ok_and(|s| s == "ImmersiveColorSet") =>
            {
                with_window(|w| w.apply_theme());
            }
            // High contrast on / off, and other system color changes.
            WM_SYSCOLORCHANGE | WM_THEMECHANGED => {
                with_window(|w| w.apply_theme());
            }
            WM_DPICHANGED => {
                let suggested = *(lparam.0 as *const RECT);
                with_window(|w| w.layout(Some(suggested)));
                return LRESULT(0);
            }
            WM_DESTROY => {
                HWND_SETTINGS.store(0, Ordering::SeqCst);
                if let Some(Some(window)) = WINDOW.with(|cell| cell.try_borrow_mut().ok().map(|mut w| w.take())) {
                    for font in [window.font, window.bold] {
                        let _ = DeleteObject(font.into());
                    }
                }
                let palette = PALETTE.replace(Palette::LIGHT_PLACEHOLDER);
                if !palette.brush.is_invalid() {
                    let _ = DeleteObject(palette.brush.into());
                }
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}
