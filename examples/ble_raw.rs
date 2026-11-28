//! Research tool: prints every Apple (company 0x004C) BLE advertisement with
//! its sender address, signal, packet type and raw manufacturer bytes.
//!   cargo run --example ble_raw -- [seconds]   (default 60)
//! Output holds nearby device addresses; keep captures out of the repository.

use std::time::{Duration, Instant};

use windows::Devices::Bluetooth::Advertisement::{
    BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher, BluetoothLEScanningMode,
};
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::DataReader;
use windows::core::Ref;

fn main() -> windows::core::Result<()> {
    let secs: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(60);
    let start = Instant::now();
    let watcher = BluetoothLEAdvertisementWatcher::new()?;
    watcher.SetScanningMode(BluetoothLEScanningMode::Active)?;
    watcher.Received(&TypedEventHandler::new(
        move |_: Ref<BluetoothLEAdvertisementWatcher>, args: Ref<BluetoothLEAdvertisementReceivedEventArgs>| {
            if let Ok(args) = args.ok() {
                print_ad(args, start);
            }
            Ok(())
        },
    ))?;
    watcher.Start()?;
    std::thread::sleep(Duration::from_secs(secs));
    watcher.Stop()?;
    Ok(())
}

fn print_ad(args: &BluetoothLEAdvertisementReceivedEventArgs, start: Instant) {
    let Ok(sections) = args.Advertisement().and_then(|a| a.ManufacturerData()) else { return };
    let Ok(n) = sections.Size() else { return };
    for i in 0..n {
        let Ok(section) = sections.GetAt(i) else { continue };
        if section.CompanyId().ok() != Some(0x004C) {
            continue;
        }
        let Ok(buffer) = section.Data() else { continue };
        let Ok(reader) = DataReader::FromBuffer(&buffer) else { continue };
        let mut bytes = vec![0u8; reader.UnconsumedBufferLength().unwrap_or(0) as usize];
        if reader.ReadBytes(&mut bytes).is_err() {
            continue;
        }
        let hex: String = bytes.iter().map(|b| format!("{b:02X}")).collect();
        println!(
            "{:8.2} {:012X} {:>4} {:?} {}",
            start.elapsed().as_secs_f32(),
            args.BluetoothAddress().unwrap_or(0),
            args.RawSignalStrengthInDBm().unwrap_or(i16::MIN),
            args.AdvertisementType().map(|t| t.0).unwrap_or(-1),
            hex
        );
    }
}
