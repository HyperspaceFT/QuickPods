//! Notification card that grows out of the tray icon, or out of the "show
//! hidden icons" chevron when the icon sits in the overflow area, and shrinks
//! back into it. Animations run in the system compositor
//! (Windows.UI.Composition), so the process does no per-frame work; the cost
//! shows up briefly in dwm.exe instead.
//!
//! Uses nothing but the windows crates, so that examples/popup_preview.rs can
//! include this file to render stills.

use std::cell::RefCell;

use windows::Foundation::{IReference, PropertyValue, Size, TimeSpan};
use windows::Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat};
use windows::System::DispatcherQueueController;
use windows::UI::Color;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::{CompositionGraphicsDevice, Compositor, ContainerVisual};
use windows::Win32::Foundation::{COLORREF, E_UNEXPECTED, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_F, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_OPEN, D2D1_GRADIENT_STOP,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ARC_SEGMENT, D2D1_ARC_SIZE_LARGE, D2D1_ARC_SIZE_SMALL, D2D1_CAP_STYLE_ROUND, D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE,
    D2D1_EXTEND_MODE_CLAMP, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_GAMMA_2_2, D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES, D2D1_ROUNDED_RECT,
    D2D1_STROKE_STYLE_PROPERTIES, D2D1_SWEEP_DIRECTION_CLOCKWISE, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1Device,
    ID2D1DeviceContext, ID2D1Factory1, ID2D1RenderTarget,
};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_NORMAL,
    DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TRIMMING,
    DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP, DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_HOSTBACKDROPBRUSH, DwmSetWindowAttribute};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    IRawElementProviderSimple, IRawElementProviderSimple_Impl, NotificationKind_Other, NotificationProcessing_ImportantMostRecent,
    ProviderOptions, ProviderOptions_ServerSideProvider, ProviderOptions_UseComThreading, UIA_NamePropertyId, UIA_PATTERN_ID,
    UIA_PROPERTY_ID, UiaClientsAreListening, UiaDisconnectProvider, UiaHostProviderFromHwnd, UiaRaiseNotificationEvent,
    UiaReturnRawElementProvider, UiaRootObjectId,
};
use windows::Win32::System::WinRT::Composition::{ICompositionDrawingSurfaceInterop, ICompositorDesktopInterop, ICompositorInterop};
use windows::Win32::System::WinRT::{CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Shell::{NOTIFYICONIDENTIFIER, QUNS_ACCEPTS_NOTIFICATIONS, SHQueryUserNotificationState, Shell_NotifyIconGetRect};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BSTR, Error, GUID, HSTRING, IUnknown, Interface, PCWSTR, Result, implement, w};
use windows_numerics::{Matrix3x2, Vector2, Vector3};

const CLASS_NAME: PCWSTR = w!("QuickPodsPopup");
const TIMER_HIDE: usize = 1;
const TIMER_DONE: usize = 2;
const TIMER_SPEAK: usize = 3;
/// A notification raised as the window first appears is dropped (measured
/// with a UI Automation listener: raised at once it never arrived, 50 ms later
/// it did), so the card is read out a moment after it shows.
const SPEAK_DELAY_MS: u32 = 200;
/// How long the card stays up, and how long it takes to shrink away.
const HOLD_MS: u32 = 2600;
const OUT_MS: f32 = 240.0;
/// The spring the card grows out with.
const DAMPING: f32 = 0.62;
const PERIOD_MS: f32 = 60.0;
/// The card starts this small, centered on the icon.
const START_SCALE: f32 = 0.18;

/// Card size in DIPs (scaled by the monitor's DPI).
pub const CARD_W: f32 = 340.0;
pub const CARD_H: f32 = 60.0;
pub const RADIUS: f32 = 12.0;
/// Battery ring: outer diameter, stroke, and the width each ring takes.
const RING_D: f32 = 26.0;
const RING_STROKE: f32 = 3.0;
const RING_CELL: f32 = 42.0;
/// Space between the card and the taskbar or screen edge.
const GAP: f32 = 12.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Glyph {
    Pair,
    Case,
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ring {
    pub glyph: Glyph,
    pub level: u8,
    pub charging: bool,
}

pub struct Content {
    pub title: String,
    pub subtitle: String,
    pub rings: Vec<Ring>,
}

thread_local! {
    static POPUP: RefCell<Option<Popup>> = const { RefCell::new(None) };
    /// The window's UI Automation element while a card is up (see Speaker).
    /// Outside POPUP, so a WM_GETOBJECT that arrives while POPUP is borrowed
    /// (during show, say) still gets it.
    static SPEAKER: RefCell<Option<IRawElementProviderSimple>> = const { RefCell::new(None) };
}

/// Whether a card should be shown now. Not while the user is in Focus, a
/// presentation or a full-screen app: then the caller leaves it to Windows'
/// own notification, which knows how to wait.
pub fn can_show() -> bool {
    unsafe { SHQueryUserNotificationState() }.is_ok_and(|state| state == QUNS_ACCEPTS_NOTIFICATIONS)
}

/// Shows `content` from the tray icon (`tray`, id 1), and has screen readers
/// say `spoken`. The window and the composition objects are made for each
/// card and released once it has gone (popup_proc), so an idle tray app holds
/// none of them. Call on the tray's UI thread, which must run a message loop.
pub fn show(tray: HWND, content: &Content, spoken: &str) -> Result<()> {
    POPUP.with(|cell| {
        let mut slot = cell.try_borrow_mut().map_err(|_| Error::from_hresult(E_UNEXPECTED))?;
        if slot.is_none() {
            *slot = Some(Popup::new()?);
        }
        let shown = match slot.as_mut() {
            Some(popup) => popup.show(tray, content).map(|()| popup.announce(spoken)),
            None => Ok(()),
        };
        // Start over next time (e.g. the GPU device was lost), which also takes
        // down a card a half-finished show left on screen.
        if shown.is_err() {
            *slot = None;
        }
        shown
    })
}

/// Releases the card while the UI thread and its dispatcher queue are still
/// alive, rather than in thread-local destructors at exit.
pub fn shutdown() {
    POPUP.with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            slot.take();
        }
    });
}

// ---------------------------------------------------------------- placing

/// Where the tray icon is on screen. Windows answers with the chevron's
/// rectangle when the icon is hidden in the overflow area.
fn icon_rect(tray: HWND) -> Option<RECT> {
    let ident = NOTIFYICONIDENTIFIER { cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32, hWnd: tray, uID: 1, guidItem: GUID::zeroed() };
    let r = unsafe { Shell_NotifyIconGetRect(&ident) }.ok()?;
    (r.right > r.left && r.bottom > r.top).then_some(r)
}

struct Placement {
    window: RECT,
    /// Card top-left and the anchor's center, relative to the window, in px.
    card: Vector2,
    from: Vector2,
    size: Vector2,
    scale: f32,
}

/// The card goes on the work-area side of the taskbar next to `anchor`, or in
/// the corner when the icon could not be found.
fn place(anchor: Option<RECT>) -> Placement {
    unsafe {
        let probe = anchor.unwrap_or_else(|| {
            let mut p = POINT::default();
            let _ = GetCursorPos(&mut p);
            RECT { left: p.x, top: p.y, right: p.x + 1, bottom: p.y + 1 }
        });
        let monitor = MonitorFromRect(&probe, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut info);
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        let s = dx as f32 / 96.0;
        let work = info.rcWork;
        let (w, h, gap) = ((CARD_W * s).round() as i32, (CARD_H * s).round() as i32, (GAP * s).round() as i32);
        let a = anchor.unwrap_or(RECT {
            left: work.right - gap - w / 2,
            top: work.bottom,
            right: work.right - gap - w / 2,
            bottom: work.bottom,
        });
        let (cx, cy) = ((a.left + a.right) / 2, (a.top + a.bottom) / 2);
        // Not i32::clamp, which panics when the work area is smaller than the card.
        let clamp_x = |x: i32| x.min(work.right - gap - w).max(work.left + gap);
        let clamp_y = |y: i32| y.min(work.bottom - gap - h).max(work.top + gap);
        let (x, y) = if cy >= work.bottom {
            (clamp_x(cx - w / 2), work.bottom - gap - h)
        } else if cy < work.top {
            (clamp_x(cx - w / 2), work.top + gap)
        } else if cx >= work.right {
            (work.right - gap - w, clamp_y(cy - h / 2))
        } else if cx < work.left {
            (work.left + gap, clamp_y(cy - h / 2))
        } else {
            (clamp_x(cx - w / 2), clamp_y(a.top - gap - h))
        };
        // Room for the spring's overshoot, and for the path from the icon.
        let (mx, my) = (w / 12, h / 6);
        let window = RECT {
            left: (x - mx).min(a.left),
            top: (y - my).min(a.top),
            right: (x + w + mx).max(a.right),
            bottom: (y + h + my).max(a.bottom),
        };
        Placement {
            window,
            card: Vector2 { X: (x - window.left) as f32, Y: (y - window.top) as f32 },
            from: Vector2 { X: (cx - window.left) as f32, Y: (cy - window.top) as f32 },
            size: Vector2 { X: w as f32, Y: h as f32 },
            scale: s,
        }
    }
}

/// Off when "Animation effects" is turned off in Windows' accessibility settings.
fn animations_enabled() -> bool {
    let mut on: i32 = 1;
    let read = unsafe {
        SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some(&mut on as *mut i32 as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0))
    };
    read.is_err() || on != 0
}

// ---------------------------------------------------------------- drawing

pub struct Theme {
    pub light: bool,
    /// Windows' "Transparency effects"; off, the card is opaque.
    pub transparent: bool,
}

impl Theme {
    /// The Windows (not app) light / dark setting, which the taskbar follows.
    pub fn current() -> Self {
        let read = |name: PCWSTR| {
            let mut value = 0u32;
            let mut size = 4u32;
            let ok = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
                    name,
                    RRF_RT_REG_DWORD,
                    None,
                    Some(&mut value as *mut u32 as *mut _),
                    Some(&mut size),
                )
            };
            ok.is_ok().then_some(value)
        };
        Theme { light: read(w!("SystemUsesLightTheme")) == Some(1), transparent: read(w!("EnableTransparency")) != Some(0) }
    }

    /// Laid over the blurred backdrop; thin enough to let it show through.
    fn tint(&self) -> Color {
        match (self.light, self.transparent) {
            (true, true) => Color { A: 140, R: 246, G: 246, B: 248 },
            (false, true) => Color { A: 120, R: 32, G: 32, B: 36 },
            (true, false) => Color { A: 255, R: 249, G: 249, B: 250 },
            (false, false) => Color { A: 255, R: 43, G: 43, B: 46 },
        }
    }

    /// Light falling on the glass from above: white at the top edge, fading
    /// out by the middle of the card.
    fn sheen(&self) -> u8 {
        if self.light { 70 } else { 28 }
    }

    /// Ring fill: green while charging, red at 20 % or below, else the app's blue.
    fn ring(&self, ring: &Ring) -> D2D1_COLOR_F {
        let rgb = |r: u8, g: u8, b: u8| D2D1_COLOR_F { r: r as f32 / 255.0, g: g as f32 / 255.0, b: b as f32 / 255.0, a: 1.0 };
        if ring.charging {
            rgb(0x22, 0xC5, 0x5E)
        } else if ring.level <= 20 {
            rgb(0xEF, 0x44, 0x44)
        } else if self.light {
            rgb(0x25, 0x63, 0xEB)
        } else {
            rgb(0x3B, 0x82, 0xF6)
        }
    }

    fn text(&self, alpha: f32) -> D2D1_COLOR_F {
        let v = if self.light { 0.0 } else { 1.0 };
        D2D1_COLOR_F { r: v, g: v, b: v, a: alpha }
    }
}

/// Draws the card's border, text and rings with Direct2D.
pub struct Painter {
    dwrite: IDWriteFactory,
}

impl Painter {
    pub fn new() -> Result<Self> {
        Ok(Painter { dwrite: unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)? } })
    }

    fn text_format(&self, weight: DWRITE_FONT_WEIGHT, size: f32) -> Result<IDWriteTextFormat> {
        unsafe {
            // The zh-CN locale makes font fallback pick a Chinese face for
            // Chinese text (device names can contain it in any UI language).
            let f = self.dwrite.CreateTextFormat(
                w!("Segoe UI Variable Text"),
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("zh-CN"),
            )?;
            f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            Ok(f)
        }
    }

    fn trimmed(&self, format: IDWriteTextFormat) -> Result<IDWriteTextFormat> {
        unsafe {
            let sign = self.dwrite.CreateEllipsisTrimmingSign(&format)?;
            let trimming = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
            format.SetTrimming(&trimming, &sign)?;
        }
        Ok(format)
    }

    /// One card of `size` px at DPI scale `s`, its top-left at the current origin.
    pub fn paint(&self, dc: &ID2D1DeviceContext, size: Vector2, s: f32, theme: &Theme, content: &Content) -> Result<()> {
        unsafe {
            // The edge catches the light at the top and fades toward the bottom.
            let white = |a: f32| D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a };
            let (top, bottom) = if theme.light { (theme.text(0.07), theme.text(0.14)) } else { (white(0.26), white(0.08)) };
            // The render target's simpler overload (the device context has its own).
            let stops = ID2D1RenderTarget::CreateGradientStopCollection(
                dc,
                &[D2D1_GRADIENT_STOP { position: 0.0, color: top }, D2D1_GRADIENT_STOP { position: 1.0, color: bottom }],
                D2D1_GAMMA_2_2,
                D2D1_EXTEND_MODE_CLAMP,
            )?;
            let border = dc.CreateLinearGradientBrush(
                &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: Vector2 { X: 0.0, Y: 0.0 }, endPoint: Vector2 { X: 0.0, Y: size.Y } },
                None,
                &stops,
            )?;
            let half = 0.5 * s;
            dc.DrawRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F { left: half, top: half, right: size.X - half, bottom: size.Y - half },
                    radiusX: RADIUS * s,
                    radiusY: RADIUS * s,
                },
                &border,
                s,
                None,
            );

            let primary = dc.CreateSolidColorBrush(&theme.text(0.92), None)?;
            let secondary = dc.CreateSolidColorBrush(&theme.text(0.62), None)?;
            // Rings sit at the right edge, one RING_CELL each; text stops short of them.
            let rings_left = size.X / s - 12.0 - RING_CELL * content.rings.len() as f32;
            let x = 16.0 * s;
            let rows = [
                (content.title.as_str(), self.trimmed(self.text_format(DWRITE_FONT_WEIGHT_SEMI_BOLD, 14.5 * s)?)?, &primary, 10.0),
                (content.subtitle.as_str(), self.trimmed(self.text_format(DWRITE_FONT_WEIGHT_NORMAL, 12.5 * s)?)?, &secondary, 31.0),
            ];
            for (text, format, brush, top) in rows {
                let wide: Vec<u16> = text.encode_utf16().collect();
                let rect = D2D_RECT_F { left: x, top: top * s, right: (rings_left - 6.0) * s, bottom: (top + 20.0) * s };
                dc.DrawText(&wide, &format, &rect, brush, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
            }
            for (i, ring) in content.rings.iter().enumerate() {
                let center = Vector2 { X: (rings_left + RING_CELL * (i as f32 + 0.5)) * s, Y: 21.0 * s };
                self.draw_ring(dc, theme, ring, center, s)?;
            }
        }
        Ok(())
    }

    /// A battery ring centered at `center` (px), a glyph inside, the percentage below.
    fn draw_ring(&self, dc: &ID2D1DeviceContext, theme: &Theme, ring: &Ring, center: Vector2, s: f32) -> Result<()> {
        unsafe {
            let factory = dc.GetFactory()?;
            let r = (RING_D - RING_STROKE) / 2.0 * s;
            let ellipse = D2D1_ELLIPSE { point: center, radiusX: r, radiusY: r };
            let track = dc.CreateSolidColorBrush(&theme.text(0.12), None)?;
            dc.DrawEllipse(&ellipse, &track, RING_STROKE * s, None);

            let fill = dc.CreateSolidColorBrush(&theme.ring(ring), None)?;
            let fraction = ring.level.min(100) as f32 / 100.0;
            if fraction >= 0.999 {
                dc.DrawEllipse(&ellipse, &fill, RING_STROKE * s, None);
            } else if fraction > 0.0 {
                // Clockwise from 12 o'clock, with round ends.
                let caps = factory.CreateStrokeStyle(
                    &D2D1_STROKE_STYLE_PROPERTIES { startCap: D2D1_CAP_STYLE_ROUND, endCap: D2D1_CAP_STYLE_ROUND, ..Default::default() },
                    None,
                )?;
                let angle = fraction * std::f32::consts::TAU;
                let path = factory.CreatePathGeometry()?;
                let sink = path.Open()?;
                sink.BeginFigure(Vector2 { X: center.X, Y: center.Y - r }, D2D1_FIGURE_BEGIN_HOLLOW);
                sink.AddArc(&D2D1_ARC_SEGMENT {
                    point: Vector2 { X: center.X + r * angle.sin(), Y: center.Y - r * angle.cos() },
                    size: D2D_SIZE_F { width: r, height: r },
                    rotationAngle: 0.0,
                    sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
                    arcSize: if fraction > 0.5 { D2D1_ARC_SIZE_LARGE } else { D2D1_ARC_SIZE_SMALL },
                });
                sink.EndFigure(D2D1_FIGURE_END_OPEN);
                sink.Close()?;
                dc.DrawGeometry(&path, &fill, RING_STROKE * s, &caps);
            }

            let ink = dc.CreateSolidColorBrush(&theme.text(0.78), None)?;
            let (cx, cy) = (center.X, center.Y);
            // One bud seen from the front: a round head over a stem, the head leaning
            // toward the middle (right for the left bud, left for the right bud).
            // `k` scales it up when it is drawn alone.
            let bud = |x: f32, lean: f32, k: f32| {
                let u = s * k;
                dc.FillEllipse(&D2D1_ELLIPSE { point: Vector2 { X: x + lean * 0.9 * u, Y: cy - 2.6 * u }, radiusX: 2.4 * u, radiusY: 2.4 * u }, &ink);
                dc.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F { left: x - 1.0 * u, top: cy - 2.6 * u, right: x + 1.0 * u, bottom: cy + 4.6 * u },
                        radiusX: 1.0 * u,
                        radiusY: 1.0 * u,
                    },
                    &ink,
                );
            };
            match ring.glyph {
                Glyph::Pair => {
                    bud(cx - 3.2 * s, 1.0, 1.0);
                    bud(cx + 3.2 * s, -1.0, 1.0);
                }
                Glyph::Left => bud(cx, 1.0, 1.25),
                Glyph::Right => bud(cx, -1.0, 1.25),
                Glyph::Case => {
                    let body = D2D_RECT_F { left: cx - 6.0 * s, top: cy - 4.5 * s, right: cx + 6.0 * s, bottom: cy + 4.5 * s };
                    dc.DrawRoundedRectangle(&D2D1_ROUNDED_RECT { rect: body, radiusX: 2.5 * s, radiusY: 2.5 * s }, &ink, 1.3 * s, None);
                    dc.DrawLine(Vector2 { X: body.left, Y: cy - 1.2 * s }, Vector2 { X: body.right, Y: cy - 1.2 * s }, &ink, 1.1 * s, None);
                }
            }

            let label = dc.CreateSolidColorBrush(&theme.text(0.72), None)?;
            let format = self.text_format(DWRITE_FONT_WEIGHT_NORMAL, 10.5 * s)?;
            format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            // A lone bud is marked L / R in front of its percentage, in every language.
            let side = match ring.glyph {
                Glyph::Left => "L ",
                Glyph::Right => "R ",
                Glyph::Pair | Glyph::Case => "",
            };
            let wide: Vec<u16> = format!("{side}{}%", ring.level).encode_utf16().collect();
            let half = RING_CELL / 2.0 * s;
            let top = cy + (RING_D / 2.0 + 1.5) * s;
            let rect = D2D_RECT_F { left: cx - half, top, right: cx + half, bottom: top + 15.0 * s };
            dc.DrawText(&wide, &format, &rect, &label, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- window

fn ms(v: f32) -> TimeSpan {
    TimeSpan { Duration: (v * 10_000.0) as i64 }
}

fn boxed(v: f32) -> Result<IReference<f32>> {
    PropertyValue::CreateSingle(v)?.cast()
}

// Drop releases the card, the window target and the UI Automation element,
// then destroys the window;
// the remaining fields then drop in order, the dispatcher queue they need last.
struct Popup {
    hwnd: HWND,
    card: Option<ContainerVisual>,
    from: Vector2,
    size: Vector2,
    root: ContainerVisual,
    graphics: CompositionGraphicsDevice,
    target: Option<DesktopWindowTarget>,
    compositor: Compositor,
    _d2d: ID2D1Device,
    painter: Painter,
    _dispatcher: DispatcherQueueController,
    /// What the card is yet to say to screen readers (TIMER_SPEAK).
    unspoken: Option<String>,
}

impl Popup {
    fn new() -> Result<Self> {
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let class = WNDCLASSW { lpfnWndProc: Some(popup_proc), hInstance: instance.into(), lpszClassName: CLASS_NAME, ..Default::default() };
            RegisterClassW(&class);
            // No redirection bitmap: the compositor draws the whole window. Layered
            // and transparent so clicks go through to whatever is underneath.
            let ex = WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT;
            let hwnd = CreateWindowExW(ex, CLASS_NAME, w!("QuickPods"), WS_POPUP, 0, 0, 1, 1, None, None, Some(instance.into()), None)?;
            let created = (|| {
                SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA)?;
                let enable: i32 = 1;
                let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_HOSTBACKDROPBRUSH, &enable as *const i32 as *const _, 4);

                let dispatcher = CreateDispatcherQueueController(DispatcherQueueOptions {
                    dwSize: size_of::<DispatcherQueueOptions>() as u32,
                    threadType: DQTYPE_THREAD_CURRENT,
                    apartmentType: DQTAT_COM_NONE,
                })?;
                let compositor = Compositor::new()?;
                let target = compositor.cast::<ICompositorDesktopInterop>()?.CreateDesktopWindowTarget(hwnd, true)?;
                let root = compositor.CreateContainerVisual()?;
                target.SetRoot(&root)?;

                // Our device only draws one small card once; the compositor
                // animates it on the GPU either way. The software rasterizer
                // (WARP) does that in a few MB, where a hardware device loads
                // the GPU driver (measured ~57 MB private on Intel graphics).
                let mut d3d: Option<ID3D11Device> = None;
                for driver in [D3D_DRIVER_TYPE_WARP, D3D_DRIVER_TYPE_HARDWARE] {
                    let made = D3D11CreateDevice(
                        None::<&IDXGIAdapter>,
                        driver,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        None,
                        D3D11_SDK_VERSION,
                        Some(&mut d3d),
                        None,
                        None,
                    );
                    if made.is_ok() {
                        break;
                    }
                }
                let dxgi: IDXGIDevice = d3d.ok_or_else(|| Error::from_hresult(E_UNEXPECTED))?.cast()?;
                let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
                let d2d = factory.CreateDevice(&dxgi)?;
                let graphics = compositor.cast::<ICompositorInterop>()?.CreateGraphicsDevice(&d2d)?;
                Ok(Popup {
                    hwnd,
                    compositor,
                    target: Some(target),
                    root,
                    graphics,
                    _d2d: d2d,
                    painter: Painter::new()?,
                    _dispatcher: dispatcher,
                    card: None,
                    from: Vector2::default(),
                    size: Vector2::default(),
                    unspoken: None,
                })
            })();
            if created.is_err() {
                let _ = DestroyWindow(hwnd);
            }
            created
        }
    }

    fn show(&mut self, tray: HWND, content: &Content) -> Result<()> {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_HIDE);
            let _ = KillTimer(Some(self.hwnd), TIMER_DONE);
        }
        let p = place(icon_rect(tray));
        let c = &self.compositor;
        let theme = Theme::current();
        let (w, h) = (p.size.X, p.size.Y);

        let card = c.CreateContainerVisual()?;
        card.SetSize(p.size)?;
        card.SetCenterPoint(Vector3 { X: w / 2.0, Y: h / 2.0, Z: 0.0 })?;
        let geometry = c.CreateRoundedRectangleGeometry()?;
        geometry.SetSize(p.size)?;
        geometry.SetCornerRadius(Vector2 { X: RADIUS * p.scale, Y: RADIUS * p.scale })?;
        card.SetClip(&c.CreateGeometricClipWithGeometry(&geometry)?)?;

        // Blurred desktop behind the card, like the taskbar's own flyouts.
        if theme.transparent {
            let backdrop = c.CreateSpriteVisual()?;
            backdrop.SetSize(p.size)?;
            backdrop.SetBrush(&c.CreateHostBackdropBrush()?)?;
            card.Children()?.InsertAtTop(&backdrop)?;
        }
        let tint = c.CreateSpriteVisual()?;
        tint.SetSize(p.size)?;
        tint.SetBrush(&c.CreateColorBrushWithColor(theme.tint())?)?;
        card.Children()?.InsertAtTop(&tint)?;
        if theme.transparent {
            let sheen = c.CreateLinearGradientBrush()?;
            sheen.SetStartPoint(Vector2 { X: 0.0, Y: 0.0 })?;
            sheen.SetEndPoint(Vector2 { X: 0.0, Y: 1.0 })?;
            let stops = sheen.ColorStops()?;
            stops.Append(&c.CreateColorGradientStopWithOffsetAndColor(0.0, Color { A: theme.sheen(), R: 255, G: 255, B: 255 })?)?;
            stops.Append(&c.CreateColorGradientStopWithOffsetAndColor(0.55, Color { A: 0, R: 255, G: 255, B: 255 })?)?;
            let light = c.CreateSpriteVisual()?;
            light.SetSize(p.size)?;
            light.SetBrush(&sheen)?;
            card.Children()?.InsertAtTop(&light)?;
        }

        let surface = self.graphics.CreateDrawingSurface(
            Size { Width: w, Height: h },
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            DirectXAlphaMode::Premultiplied,
        )?;
        unsafe {
            let interop: ICompositionDrawingSurfaceInterop = surface.cast()?;
            let mut offset = POINT::default();
            let dc: ID2D1DeviceContext = interop.BeginDraw(None, &mut offset)?;
            dc.SetDpi(96.0, 96.0);
            dc.SetTransform(&Matrix3x2::translation(offset.x as f32, offset.y as f32));
            dc.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
            dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let painted = self.painter.paint(&dc, p.size, p.scale, &theme, content);
            interop.EndDraw()?;
            painted?;
        }
        let sprite = c.CreateSpriteVisual()?;
        sprite.SetSize(p.size)?;
        sprite.SetBrush(&c.CreateSurfaceBrushWithSurface(&surface)?)?;
        card.Children()?.InsertAtTop(&sprite)?;

        let animate = animations_enabled();
        let end = Vector3 { X: p.card.X, Y: p.card.Y, Z: 0.0 };
        if animate {
            // Start small and transparent, centered on the icon.
            card.SetOffset(Vector3 { X: p.from.X - w / 2.0, Y: p.from.Y - h / 2.0, Z: 0.0 })?;
            card.SetScale(Vector3 { X: START_SCALE, Y: START_SCALE, Z: 1.0 })?;
            card.SetOpacity(0.0)?;
        } else {
            card.SetOffset(end)?;
        }
        self.root.Children()?.RemoveAll()?;
        self.root.Children()?.InsertAtTop(&card)?;

        unsafe {
            let r = p.window;
            SetWindowPos(self.hwnd, Some(HWND_TOPMOST), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOACTIVATE | SWP_SHOWWINDOW)?;
        }

        if animate {
            for (property, target) in [("Offset.X", end.X), ("Offset.Y", end.Y), ("Scale.X", 1.0), ("Scale.Y", 1.0)] {
                let spring = c.CreateSpringScalarAnimation()?;
                spring.SetDampingRatio(DAMPING)?;
                spring.SetPeriod(ms(PERIOD_MS))?;
                spring.SetFinalValue(&boxed(target)?)?;
                card.StartAnimation(&HSTRING::from(property), &spring)?;
            }
            let fade = c.CreateScalarKeyFrameAnimation()?;
            fade.InsertKeyFrame(1.0, 1.0)?;
            fade.SetDuration(ms(140.0))?;
            card.StartAnimation(&HSTRING::from("Opacity"), &fade)?;
        }

        self.card = Some(card);
        self.from = p.from;
        self.size = p.size;
        unsafe {
            SetTimer(Some(self.hwnd), TIMER_HIDE, HOLD_MS, None);
        }
        Ok(())
    }

    /// Names the window after the card and, when a screen reader is running,
    /// has it read `text` out shortly. Best effort: the card shows either way.
    fn announce(&mut self, text: &str) {
        let speaker: IRawElementProviderSimple = Speaker { hwnd: self.hwnd, name: text.to_string() }.into();
        if let Some(old) = SPEAKER.with(|cell| cell.replace(Some(speaker))) {
            unsafe {
                let _ = UiaDisconnectProvider(&old);
            }
        }
        self.unspoken = Some(text.to_string());
        unsafe {
            SetTimer(Some(self.hwnd), TIMER_SPEAK, SPEAK_DELAY_MS, None);
        }
    }

    fn speak(&mut self) {
        let speaker = SPEAKER.with(|cell| cell.borrow().clone());
        let (Some(speaker), Some(text)) = (speaker, self.unspoken.take()) else { return };
        unsafe {
            if UiaClientsAreListening().as_bool() {
                let _ = UiaRaiseNotificationEvent(
                    &speaker,
                    NotificationKind_Other,
                    // Read even while something else is being said; a newer card replaces an older one.
                    NotificationProcessing_ImportantMostRecent,
                    &BSTR::from(text.as_str()),
                    &BSTR::from("QuickPods.card"),
                );
            }
        }
    }

    /// Shrinks the card back into the icon; the window hides once that is done.
    fn hide(&self) -> Result<()> {
        let Some(card) = &self.card else { return Ok(()) };
        let c = &self.compositor;
        let ease = c.CreateCubicBezierEasingFunction(Vector2 { X: 0.4, Y: 0.0 }, Vector2 { X: 1.0, Y: 1.0 })?;
        let (w, h) = (self.size.X, self.size.Y);
        for (property, target, duration) in [
            ("Offset.X", self.from.X - w / 2.0, OUT_MS),
            ("Offset.Y", self.from.Y - h / 2.0, OUT_MS),
            ("Scale.X", START_SCALE, OUT_MS),
            ("Scale.Y", START_SCALE, OUT_MS),
            ("Opacity", 0.0, OUT_MS * 0.8),
        ] {
            let a = c.CreateScalarKeyFrameAnimation()?;
            a.InsertKeyFrameWithEasingFunction(1.0, target, &ease)?;
            a.SetDuration(ms(duration))?;
            card.StartAnimation(&HSTRING::from(property), &a)?;
        }
        Ok(())
    }

    /// True once the card is gone (TIMER_DONE, or hiding without animation),
    /// when the whole popup can be released.
    fn on_timer(&mut self, id: usize) -> bool {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), id);
        }
        if id == TIMER_SPEAK {
            self.speak();
            return false;
        }
        if id == TIMER_HIDE && animations_enabled() && self.hide().is_ok() {
            unsafe {
                SetTimer(Some(self.hwnd), TIMER_DONE, OUT_MS as u32 + 40, None);
            }
            return false;
        }
        true
    }
}

impl Drop for Popup {
    fn drop(&mut self) {
        // The window target goes before its window; the rest after.
        self.card = None;
        self.target = None;
        unsafe {
            if let Some(speaker) = SPEAKER.with(|cell| cell.take()) {
                let _ = UiaDisconnectProvider(&speaker);
                // Tells UI Automation the window's element is going away.
                UiaReturnRawElementProvider(self.hwnd, WPARAM(0), LPARAM(0), None);
            }
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// The card's window as UI Automation sees it. The card is drawn by the
/// compositor and has no text of its own, so without this a screen reader
/// has nothing to read: the element carries the card's words as its name and
/// raises a notification with them when the card appears.
#[implement(IRawElementProviderSimple)]
struct Speaker {
    hwnd: HWND,
    name: String,
}

impl IRawElementProviderSimple_Impl for Speaker_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(ProviderOptions_ServerSideProvider | ProviderOptions_UseComThreading)
    }

    fn GetPatternProvider(&self, _: UIA_PATTERN_ID) -> Result<IUnknown> {
        // S_OK and no object: the card supports no control patterns.
        Err(Error::empty())
    }

    fn GetPropertyValue(&self, id: UIA_PROPERTY_ID) -> Result<VARIANT> {
        // Empty for everything else, which the window's own element supplies.
        Ok(if id == UIA_NamePropertyId { VARIANT::from(self.name.as_str()) } else { VARIANT::default() })
    }

    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        unsafe { UiaHostProviderFromHwnd(self.hwnd) }
    }
}

extern "system" fn popup_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => return LRESULT(HTTRANSPARENT as isize),
        WM_GETOBJECT if lparam.0 as i32 == UiaRootObjectId => {
            let speaker = SPEAKER.with(|cell| cell.try_borrow().ok().and_then(|s| s.clone()));
            if let Some(speaker) = speaker {
                return unsafe { UiaReturnRawElementProvider(hwnd, wparam, lparam, &speaker) };
            }
        }
        WM_TIMER => {
            let handled = POPUP.with(|cell| {
                let Ok(mut slot) = cell.try_borrow_mut() else { return false };
                let Some(popup) = slot.as_mut() else { return false };
                if popup.on_timer(wparam.0) {
                    // Nothing is showing: give back the memory the compositor
                    // and the drawing device hold (and destroy this window)
                    // until the next card.
                    *slot = None;
                }
                true
            });
            if handled {
                return LRESULT(0);
            }
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
