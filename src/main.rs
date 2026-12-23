// No console window in release builds; debug builds keep it for logging.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod autopause;
mod autostart;
mod ble;
mod darkmenu;
mod gamemic;
mod hotkey;
mod log;
mod media;
mod popup;
mod settings;
mod settings_window;
mod tray;

use std::process::ExitCode;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows::Win32::System::Threading::CreateMutexW;
use windows::core::w;

fn main() -> windows::core::Result<ExitCode> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(command) = args.first() {
        return cli(command, args.get(1).map(String::as_str));
    }
    unsafe {
        // One instance per user session; the handle lives until the process exits.
        let _instance = CreateMutexW(None, true, w!("Local\\QuickPods.SingleInstance"))?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            tray::notify_running_instance();
            return Ok(ExitCode::SUCCESS);
        }
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
    }
    tray::run()?;
    Ok(ExitCode::SUCCESS)
}

/// Command-line diagnostics, for bug reports and testing without the tray:
///   quickpods --diag [seconds]    headsets, their state and AirPods BLE broadcasts
///                                 (10 s unless given)
///   quickpods --connect [name]    connect and print how long audio took
///   quickpods --disconnect [name]
fn cli(command: &str, target: Option<&str>) -> windows::core::Result<ExitCode> {
    unsafe {
        // Release builds have no console of their own; write to the caller's.
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
    }
    let mut stack = audio::AudioStack::new()?;
    let discovery = Instant::now();
    let headsets = stack.discover()?;
    let cold = discovery.elapsed();
    let warm = Instant::now();
    stack.discover()?;
    let warm = warm.elapsed();
    let pick = || {
        headsets
            .iter()
            .find(|h| target.is_some_and(|t| h.name.to_lowercase().contains(&t.to_lowercase())))
            .or_else(|| target.is_none().then(|| headsets.iter().find(|h| h.is_apple())).flatten())
            .cloned()
    };
    match command {
        "--diag" => {
            println!("QuickPods {}", env!("CARGO_PKG_VERSION"));
            println!("discovery: {} ms cold, {} ms warm", cold.as_millis(), warm.as_millis());
            for h in &headsets {
                let status = stack.status(h)?;
                println!(
                    "\n{}{}  address {:012X}  vid {:04X?}  pid {:04X?}",
                    h.name,
                    if h.is_apple() { "  [Apple]" } else { "" },
                    h.address,
                    h.vid,
                    h.pid
                );
                println!("  link {:?}  stereo {}  hands-free {}", status.link, status.stereo, status.hands_free);
                for f in &h.filters {
                    println!("  {:?} filter ({} endpoints): {}", f.kind, f.endpoints.len(), f.id);
                }
            }
            let listen = target.and_then(|s| s.parse().ok()).unwrap_or(10);
            println!("\nListening for AirPods BLE broadcasts for {listen} s...");
            let start = Instant::now();
            let _watcher = ble::start(move |ad| {
                println!(
                    "  {:>7.2} s  model {:04X}  rssi {:>4}  left {:?}  right {:?}  case {:?}  status {:02X} (in ear L {} R {})",
                    ad.seen.duration_since(start).as_secs_f32(),
                    ad.model, ad.rssi, ad.battery.left, ad.battery.right, ad.battery.case, ad.status, ad.wear.left, ad.wear.right
                );
            });
            if let Err(e) = &_watcher {
                println!("  BLE watcher failed: {}", e.message());
                return Ok(ExitCode::FAILURE);
            }
            std::thread::sleep(Duration::from_secs(listen));
        }
        "--connect" | "--disconnect" => {
            let Some(h) = pick() else {
                println!("no matching headset");
                return Ok(ExitCode::FAILURE);
            };
            let started = Instant::now();
            if command == "--connect" {
                match stack.connect(&h, Duration::from_secs(20)) {
                    Ok(took) => println!("{}: audio ready in {} ms", h.name, took.as_millis()),
                    Err(e) => {
                        println!("{}: connect failed: {e:?}", h.name);
                        return Ok(ExitCode::FAILURE);
                    }
                }
            } else {
                match stack.disconnect(&h) {
                    Ok(()) => println!("{}: disconnect sent ({} ms)", h.name, started.elapsed().as_millis()),
                    Err(e) => {
                        println!("{}: disconnect failed: {}", h.name, e.message());
                        return Ok(ExitCode::FAILURE);
                    }
                }
            }
        }
        _ => {
            println!("usage: quickpods [--diag [seconds] | --connect [name] | --disconnect [name]]");
            return Ok(ExitCode::FAILURE);
        }
    }
    Ok(ExitCode::SUCCESS)
}
