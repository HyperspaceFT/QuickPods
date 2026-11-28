//! Shows the app's notification card without AirPods:
//!   cargo run --release --example popup_preview -- cards.png [zh|en]   every state, as a still
//!   cargo run --release --example popup_preview -- --live [zh|en]      each state on screen in turn
//! The still has no blurred backdrop (it exists only on screen), so cards get an
//! opaque fill of about the same colour.

#[allow(dead_code)]
#[path = "../src/popup.rs"]
mod popup;

use std::time::{Duration, Instant};

use popup::{CARD_H, CARD_W, Content, Glyph, Painter, RADIUS, Ring, Theme};
use windows::Win32::Foundation::{GENERIC_WRITE, HWND};
use windows::Win32::Graphics::Direct2D::Common::{D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT};
use windows::Win32::Graphics::Direct2D::{
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_RENDER_TARGET_PROPERTIES, D2D1_ROUNDED_RECT, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
    D2D1CreateFactory, ID2D1DeviceContext, ID2D1Factory1,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory, WICBitmapCacheOnLoad,
    WICBitmapEncoderNoCache,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage};
use windows::core::{HSTRING, Interface, Result};
use windows_numerics::{Matrix3x2, Vector2};

fn samples(zh: bool) -> Vec<Content> {
    let t = |a: &str, b: &str| if zh { a.to_string() } else { b.to_string() };
    let ring = |glyph, level, charging| Ring { glyph, level, charging };
    let card = |subtitle: String, rings| Content { title: "AirPods Pro".into(), subtitle, rings };
    vec![
        card(t("已连接 · 用时 3.2 秒", "Connected · 3.2 s"), vec![ring(Glyph::Pair, 76, false)]),
        card(t("已连接 · 用时 2.9 秒", "Connected · 2.9 s"), vec![ring(Glyph::Case, 54, false), ring(Glyph::Pair, 76, true)]),
        card(t("已连接 · 用时 2.8 秒", "Connected · 2.8 s"), vec![ring(Glyph::Left, 80, false)]),
        card(t("电量低 · 剩余 18%", "Battery low · 18% left"), vec![ring(Glyph::Pair, 18, false)]),
        card(t("已连接 · 用时 3.0 秒", "Connected · 3.0 s"), vec![]),
        card(t("已断开 · 已放回充电盒", "Disconnected · in the case"), vec![ring(Glyph::Case, 100, false), ring(Glyph::Pair, 60, true)]),
    ]
}

fn main() -> Result<()> {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let zh = !args.iter().any(|a| a == "en");
    if args.iter().any(|a| a == "--live") {
        return live(zh);
    }
    render(args.first().map(String::as_str).unwrap_or("cards.png"), zh)
}

/// Each sample on screen in turn. There is no tray icon here, so the card
/// comes from the corner of the screen.
fn live(zh: bool) -> Result<()> {
    for content in samples(zh) {
        println!("showing: {}", content.subtitle);
        popup::show(HWND::default(), &content, &format!("{}, {}", content.title, content.subtitle))?;
        let until = Instant::now() + Duration::from_millis(3300);
        while Instant::now() < until {
            let mut msg = MSG::default();
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    popup::shutdown();
    Ok(())
}

/// Every sample, stacked, into a PNG at 1.5x.
fn render(out: &str, zh: bool) -> Result<()> {
    let painter = Painter::new()?;
    let theme = Theme::current();
    let cards = samples(zh);
    let s = 1.5f32;
    let size = Vector2 { X: (CARD_W * s).round(), Y: (CARD_H * s).round() };
    let (pad, gap) = (20.0 * s, 14.0 * s);
    let width = (size.X + 2.0 * pad) as u32;
    let height = (size.Y * cards.len() as f32 + gap * (cards.len() - 1) as f32 + 2.0 * pad) as u32;
    unsafe {
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let bitmap = wic.CreateBitmap(width, height, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)?;
        let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        let target = factory.CreateWicBitmapRenderTarget(
            &bitmap,
            &D2D1_RENDER_TARGET_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            },
        )?;
        let dc: ID2D1DeviceContext = target.cast()?;
        dc.BeginDraw();
        let (wall, card) = if theme.light {
            (D2D1_COLOR_F { r: 0.86, g: 0.88, b: 0.91, a: 1.0 }, D2D1_COLOR_F { r: 0.975, g: 0.975, b: 0.98, a: 1.0 })
        } else {
            (D2D1_COLOR_F { r: 0.10, g: 0.11, b: 0.13, a: 1.0 }, D2D1_COLOR_F { r: 0.17, g: 0.17, b: 0.18, a: 1.0 })
        };
        dc.Clear(Some(&wall));
        dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        let fill = dc.CreateSolidColorBrush(&card, None)?;
        for (i, content) in cards.iter().enumerate() {
            let top = pad + i as f32 * (size.Y + gap);
            dc.SetTransform(&Matrix3x2::translation(pad, top));
            dc.FillRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F { left: 0.0, top: 0.0, right: size.X, bottom: size.Y },
                    radiusX: RADIUS * s,
                    radiusY: RADIUS * s,
                },
                &fill,
            );
            painter.paint(&dc, size, s, &theme, content)?;
        }
        dc.EndDraw(None, None)?;

        let stream = wic.CreateStream()?;
        stream.InitializeFromFilename(&HSTRING::from(out), GENERIC_WRITE.0)?;
        let encoder = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
        let Some(frame) = frame else { return Ok(()) };
        frame.Initialize(None)?;
        frame.WriteSource(&bitmap, std::ptr::null())?;
        frame.Commit()?;
        encoder.Commit()?;
    }
    println!("wrote {out} ({width}x{height})");
    Ok(())
}
