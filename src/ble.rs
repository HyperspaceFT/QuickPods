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
//!
//! In-ear detection reads status bits 0x02 and 0x08 as described by community
//! reverse engineering (not by Apple). Every change of the status byte is
//! logged so the mapping can be checked against real wear. Checked on AirPods
//! Pro 3 (2026-11): the mapping holds, but only one bud broadcasts at a time.
//! It reports its own state at once, while its bit for the other bud can stay
//! stale for minutes, changing mostly when the broadcasting role moves.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use windows::Devices::Bluetooth::Advertisement::{
    BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher,
    BluetoothLEAdvertisementWatcherStatus, BluetoothLEScanningMode,
};
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::DataReader;
use windows::core::Ref;

const APPLE_COMPANY_ID: u16 = 0x004C;
const PROXIMITY_PAIRING: u8 = 0x07;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Battery {
    /// Percent, None when the bud or case does not report.
    pub left: Option<u8>,
    pub right: Option<u8>,
    pub case: Option<u8>,
    pub charging_left: bool,
    pub charging_right: bool,
    pub charging_case: bool,
}

/// Which buds are in an ear.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Wear {
    pub left: bool,
    pub right: bool,
}

impl Wear {
    pub fn count(self) -> u8 {
        self.left as u8 + self.right as u8
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PodsAdvertisement {
    pub model: u16,
    pub battery: Battery,
    /// Raw status byte, kept for the log.
    pub status: u8,
    pub wear: Wear,
    pub rssi: i16,
    /// Sender's Bluetooth address (random, changes every few minutes).
    pub address: u64,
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

/// In-ear flags from the status byte: 0x02 for the bud sending the
/// advertisement, 0x08 for the other one. Bit 0x20 set means the sender is the
/// left bud, the same bit that orders the battery nibbles in `parse`.
pub fn wear(status: u8) -> Wear {
    let (this, other) = (status & 0x02 != 0, status & 0x08 != 0);
    if status & 0x20 != 0 { Wear { left: this, right: other } } else { Wear { left: other, right: this } }
}

/// Tells the user's own AirPods from other pairs of the same model nearby.
/// Advertisements carry no identity that can be read without Apple's keys,
/// and each bud sends from its own address, which changes every few minutes.
/// So senders are trusted by evidence:
/// - with nobody trusted, the strongest sender is (the pair being worn, or the
///   case just opened, is normally much closer than anyone else's);
/// - a new address is trusted when it reports the same battery levels as the
///   trusted pair (the other bud, or a new address after rotation);
/// - a sender clearly stronger than the trusted pair takes over (the user's
///   case opened at the desk while another pair had been followed).
///
/// Signal alone is not enough: worn buds read anywhere from -45 to -80 dBm,
/// which overlaps another pair a few metres away.
#[derive(Default)]
pub struct Senders {
    seen: HashMap<u64, Sender>,
    /// Last battery reading from a trusted sender.
    battery: Option<Battery>,
}

struct Sender {
    /// Smoothed RSSI, so that one strong or weak reading does not decide.
    rssi: f32,
    last: Instant,
    trusted: bool,
}

impl Senders {
    /// How much stronger than the trusted pair another sender must be to take over.
    const TAKEOVER: f32 = 8.0;
    /// Senders quiet for this long are forgotten (addresses rotate).
    const FORGET: Duration = Duration::from_secs(30);

    pub fn accept(&mut self, ad: &PodsAdvertisement) -> bool {
        let at = ad.seen;
        self.seen.retain(|_, s| at.saturating_duration_since(s.last) < Self::FORGET);
        let sender = self.seen.entry(ad.address).or_insert(Sender { rssi: ad.rssi as f32, last: at, trusted: false });
        sender.rssi = 0.7 * sender.rssi + 0.3 * ad.rssi as f32;
        sender.last = at;
        let (rssi, trusted) = (sender.rssi, sender.trusted);
        let best_trusted = self.seen.values().filter(|s| s.trusted).map(|s| s.rssi).reduce(f32::max);
        let accept = trusted
            || match best_trusted {
                None => self.seen.values().all(|s| s.rssi <= rssi),
                Some(best) if rssi >= best + Self::TAKEOVER => {
                    self.seen.values_mut().for_each(|s| s.trusted = false);
                    true
                }
                Some(_) => self.battery.is_some_and(|b| same_battery(&b, &ad.battery)),
            };
        if accept {
            if let Some(sender) = self.seen.get_mut(&ad.address) {
                sender.trusted = true;
            }
            self.battery = Some(ad.battery);
        }
        accept
    }

    pub fn clear(&mut self) {
        self.seen.clear();
        self.battery = None;
    }
}

/// Both readings name at least one bud, and every bud both name is within a
/// few percent (levels come in steps of 10).
fn same_battery(a: &Battery, b: &Battery) -> bool {
    let pairs = [(a.left, b.left), (a.right, b.right)];
    let both: Vec<(u8, u8)> = pairs.into_iter().filter_map(|(x, y)| x.zip(y)).collect();
    !both.is_empty() && both.iter().all(|&(x, y)| x.abs_diff(y) <= 10)
}

/// Starts watching; `on_ad` runs on a thread-pool thread for every AirPods
/// advertisement. Dropping the returned watcher stops it.
pub struct Watcher(BluetoothLEAdvertisementWatcher);

impl Watcher {
    /// Windows can stop a watcher by itself (status Aborted, e.g. when the
    /// radio goes away), and it then hears nothing until started anew. Seen
    /// 2026-12: a copy started at sign-in heard nothing for hours, while a
    /// fresh watcher picked the AirPods up within a second. Just after Start
    /// the status is still Created (Started some 250 ms later), which is not
    /// stopped.
    pub fn stopped(&self) -> bool {
        self.0.Status().is_ok_and(|s| {
            s == BluetoothLEAdvertisementWatcherStatus::Stopped || s == BluetoothLEAdvertisementWatcherStatus::Aborted
        })
    }
}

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
                status: bytes[5],
                wear: wear(bytes[5]),
                rssi: args.RawSignalStrengthInDBm().unwrap_or(i16::MIN),
                address: args.BluetoothAddress().unwrap_or(0),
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
    fn wear_follows_the_sender_side() {
        // 0x2B: sender is left (0x20), sender in ear (0x02), other in ear (0x08).
        assert_eq!(wear(0x2B), Wear { left: true, right: true });
        // 0x22: sender (left) in ear, other out.
        assert_eq!(wear(0x22), Wear { left: true, right: false });
        // 0x02: sender is right and in ear, other (left) out.
        assert_eq!(wear(0x02), Wear { left: false, right: true });
        assert_eq!(wear(0x21).count(), 0);
    }

    #[test]
    fn rejects_other_messages() {
        assert!(parse(&[0x10, 0x05, 0x01]).is_none());
        assert!(parse(&[0x07, 0x19]).is_none());
    }

    fn ad(address: u64, rssi: i16, ms: u64, levels: (u8, u8), start: Instant) -> PodsAdvertisement {
        PodsAdvertisement {
            model: 0x2027,
            battery: Battery { left: Some(levels.0), right: Some(levels.1), case: None, ..Battery::default() },
            status: 0x0B,
            wear: Wear::default(),
            rssi,
            address,
            seen: start + Duration::from_millis(ms),
        }
    }

    #[test]
    fn senders_keep_to_our_pair() {
        let mut senders = Senders::default();
        let t = Instant::now();
        // Our buds report 60/60; another pair nearby 20/20 and is a bit weaker.
        assert!(senders.accept(&ad(1, -60, 0, (60, 60), t)));
        assert!(!senders.accept(&ad(9, -74, 300, (20, 20), t)));
        // Our other bud, from a new address and weaker for now: same battery.
        assert!(senders.accept(&ad(2, -76, 600, (60, 60), t)));
        // The other pair is not let in when ours fade for a moment.
        assert!(senders.accept(&ad(1, -79, 900, (60, 60), t)));
        assert!(!senders.accept(&ad(9, -70, 1200, (20, 20), t)));
        assert!(!senders.accept(&ad(9, -70, 1500, (20, 20), t)));
    }

    #[test]
    fn senders_strongest_starts_and_can_take_over() {
        let mut senders = Senders::default();
        let t = Instant::now();
        // Only another pair around: it is followed.
        assert!(senders.accept(&ad(9, -74, 0, (20, 20), t)));
        // Our case opened at the desk, much stronger: ours from now on.
        assert!(senders.accept(&ad(1, -48, 500, (60, 60), t)));
        assert!(!senders.accept(&ad(9, -74, 900, (20, 20), t)));
        // After everything has been quiet, the strongest is trusted again.
        assert!(senders.accept(&ad(3, -70, 60_000, (60, 60), t)));
    }
}
