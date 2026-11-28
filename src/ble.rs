//! Listens for the "proximity pairing" BLE advertisements AirPods broadcast
//! while out of the case or with the case lid open, and decodes battery levels.
//!
//! Layout of Apple manufacturer data (company 0x004C) for message type 0x07, as
//! documented by the OpenPods / LibrePods projects:
//!   [0] 0x07 type  [1] length  [2] prefix  [3..5] model (little endian, equals
//!   the classic Bluetooth product id)  [5] status  [6] left/right battery
//!   nibbles  [7] charging flags (high nibble) | case battery (low nibble)
//!   [8] lid  [9] color  [10..] encrypted payload
//! Battery nibbles are 0-10 (x10 %), 15 when unknown. Status bit 0x20 tells
//! which nibble belongs to which bud.

use std::time::Instant;

use windows::Devices::Bluetooth::Advertisement::{
    BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher,
    BluetoothLEScanningMode,
};
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::DataReader;
use windows::core::Ref;

const APPLE_COMPANY_ID: u16 = 0x004C;
const PROXIMITY_PAIRING: u8 = 0x07;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Battery {
    /// Percent, None when the bud or case does not report.
    pub left: Option<u8>,
    pub right: Option<u8>,
    pub case: Option<u8>,
    pub charging_left: bool,
    pub charging_right: bool,
    pub charging_case: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct PodsAdvertisement {
    pub model: u16,
    pub battery: Battery,
    pub rssi: i16,
    pub seen: Instant,
}

pub fn parse(data: &[u8]) -> Option<(u16, Battery)> {
    if data.len() < 9 || data[0] != PROXIMITY_PAIRING {
        return None;
    }
    let model = u16::from_le_bytes([data[3], data[4]]);
    let status = data[5];
    let levels = data[6];
    let flags = data[7] >> 4;
    let flipped = status & 0x20 == 0;
    let (left, right) = if flipped { (levels >> 4, levels & 0x0F) } else { (levels & 0x0F, levels >> 4) };
    let percent = |n: u8| (n <= 10).then_some(n * 10);
    Some((
        model,
        Battery {
            left: percent(left),
            right: percent(right),
            case: percent(data[7] & 0x0F),
            charging_left: flags & if flipped { 0b0010 } else { 0b0001 } != 0,
            charging_right: flags & if flipped { 0b0001 } else { 0b0010 } != 0,
            charging_case: flags & 0b0100 != 0,
        },
    ))
}

/// Starts watching; `on_ad` runs on a thread-pool thread for every AirPods
/// advertisement. Dropping the returned watcher stops it.
pub struct Watcher(BluetoothLEAdvertisementWatcher);

impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.0.Stop();
    }
}

pub fn start(on_ad: impl Fn(PodsAdvertisement) + Send + 'static) -> windows::core::Result<Watcher> {
    let watcher = BluetoothLEAdvertisementWatcher::new()?;
    // Proximity pairing data is in the advertisement itself, so passive scanning
    // (no scan requests) is enough and costs less power.
    watcher.SetScanningMode(BluetoothLEScanningMode::Passive)?;
    watcher.Received(&TypedEventHandler::new(
        move |_: Ref<BluetoothLEAdvertisementWatcher>, args: Ref<BluetoothLEAdvertisementReceivedEventArgs>| {
            if let Ok(args) = args.ok() {
                if let Some(ad) = decode(args) {
                    on_ad(ad);
                }
            }
            Ok(())
        },
    ))?;
    watcher.Start()?;
    Ok(Watcher(watcher))
}

fn decode(args: &BluetoothLEAdvertisementReceivedEventArgs) -> Option<PodsAdvertisement> {
    let sections = args.Advertisement().ok()?.ManufacturerData().ok()?;
    for i in 0..sections.Size().ok()? {
        let section = sections.GetAt(i).ok()?;
        if section.CompanyId().ok()? != APPLE_COMPANY_ID {
            continue;
        }
        let buffer = section.Data().ok()?;
        let reader = DataReader::FromBuffer(&buffer).ok()?;
        let mut bytes = vec![0u8; reader.UnconsumedBufferLength().ok()? as usize];
        reader.ReadBytes(&mut bytes).ok()?;
        if let Some((model, battery)) = parse(&bytes) {
            return Some(PodsAdvertisement {
                model,
                battery,
                rssi: args.RawSignalStrengthInDBm().unwrap_or(i16::MIN),
                seen: Instant::now(),
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_levels_and_charging() {
        // model 0x2014, status 0x2B (bit 0x20 set: not flipped), left 0x5 -> 50 %,
        // right 0x8 -> 80 %, case 0x3 -> 30 % and charging case (0x4).
        let data = [0x07, 0x19, 0x01, 0x14, 0x20, 0x2B, 0x85, 0x43, 0x01, 0x00, 0x00];
        let (model, b) = parse(&data).unwrap();
        assert_eq!(model, 0x2014);
        assert_eq!((b.left, b.right, b.case), (Some(50), Some(80), Some(30)));
        assert!(b.charging_case && !b.charging_left && !b.charging_right);
    }

    #[test]
    fn flipped_and_unknown() {
        // status bit 0x20 clear: high nibble is left; 0xF means unknown.
        let data = [0x07, 0x19, 0x01, 0x27, 0x20, 0x0B, 0xF9, 0x2F, 0x01, 0x00, 0x00];
        let (model, b) = parse(&data).unwrap();
        assert_eq!(model, 0x2027);
        assert_eq!((b.left, b.right, b.case), (None, Some(90), None));
        assert!(b.charging_left && !b.charging_right);
    }

    #[test]
    fn rejects_other_messages() {
        assert!(parse(&[0x10, 0x05, 0x01]).is_none());
        assert!(parse(&[0x07, 0x19]).is_none());
    }
}
