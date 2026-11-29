//! Bluetooth headset discovery and fast connect / disconnect through the
//! Windows audio stack, and the default microphone (gamemic.rs).
//!
//! Connecting sends the KSPROPSETID_BtAudio one-shot reconnect to every
//! kernel-streaming filter that belongs to the headset. Measurements with the
//! QuickPods probe (see probe/README.md) showed why "every filter" matters:
//! - the stereo (A2DP) command is only accepted by the bthenum filter, which
//!   exists only while the headset is disconnected;
//! - on Intel Smart Sound Bluetooth offload machines the hands-free command is
//!   only accepted by the intelaudio filter;
//! - with hands-free enabled, triggering stereo alone left audio waiting
//!   ~12 s for hands-free, while triggering both had audio in 3-5 s.
//! Disconnecting drops the ACL link, which works on every driver path.

use std::collections::{HashMap, HashSet};
use std::mem::size_of;
use std::time::{Duration, Instant};

use windows::Win32::Devices::Bluetooth::{
    BLUETOOTH_DEVICE_INFO, BLUETOOTH_FIND_RADIO_PARAMS, BluetoothFindFirstRadio,
    BluetoothFindRadioClose, BluetoothGetDeviceInfo,
};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_PropertyW, CM_Get_Device_ID_List_SizeW, CM_Get_Device_ID_ListW,
    CM_LOCATE_DEVNODE_PHANTOM, CM_Locate_DevNodeW, CR_SUCCESS,
};
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_ContainerId, DEVPKEY_Device_FriendlyName, DEVPROP_TYPE_GUID,
    DEVPROP_TYPE_STRING, DEVPROPTYPE,
};
use windows::Win32::Foundation::{CloseHandle, DEVPROPKEY, HANDLE, PROPERTYKEY};
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, DEVICE_STATE_NOTPRESENT, DEVICE_STATEMASK_ALL, IConnector,
    ERole, IDeviceTopology, IMMDevice, IMMDeviceEnumerator, IMMEndpoint, MMDeviceEnumerator, eAll,
    eCapture,
};
use windows::Win32::Media::KernelStreaming::{IKsControl, KSIDENTIFIER};
use windows::Win32::System::Com::StructuredStorage::{PropVariantToGUID, PropVariantToStringAlloc};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::core::{GUID, HSTRING, Interface, PWSTR};

use crate::log::log;

const KSPROPSETID_BT_AUDIO: GUID = GUID::from_u128(0x7fa06c40_b8f6_4c7e_8556_e8c33a12e54d);
const KSPROPERTY_ONESHOT_RECONNECT: u32 = 0;
const KSPROPERTY_ONESHOT_DISCONNECT: u32 = 1;
const KSPROPERTY_TYPE_GET: u32 = 0x1;
/// CTL_CODE(FILE_DEVICE_BLUETOOTH, 0x03, METHOD_BUFFERED, FILE_ANY_ACCESS) from bthioctl.h.
const IOCTL_BTH_DISCONNECT_DEVICE: u32 = 0x0041_000C;
const CM_GETIDLIST_FILTER_ENUMERATOR: u32 = 0x1;
const RETRY_INTERVAL: Duration = Duration::from_secs(3);
const APPLE_VID: u16 = 0x004C;

const PKEY_DEVICE_INTERFACE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x026e516e_b814_414b_83cd_856d6fef4822),
    pid: 2,
};
const PKEY_DEVICE_CONTAINER_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x8c7ed206_3f8a_4827_b3ab_ae9e1faefc6c),
    pid: 2,
};
/// An endpoint's full name, "Microphone Array (Realtek(R) Audio)".
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};
/// The bus the endpoint's device is on; "ROOT" for virtual (software) devices.
const PKEY_DEVICE_ENUMERATOR_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 24,
};
const PKEY_AUDIO_ENDPOINT_JACK_SUBTYPE: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x1da5d803_d492_4edd_8c23_e0c0ffee7f0e),
    pid: 8,
};
/// KSNODETYPE_MICROPHONE_ARRAY: a laptop's built-in microphones.
const MICROPHONE_ARRAY: &str = "{DFF21BE5-F70F-11D0-B917-00A0C9223196}";

/// Windows' own interface for choosing the default device (what the Sound
/// settings use). It is not documented; the vtable order is the one other
/// tools have relied on since Windows 7. Only SetDefaultEndpoint is called,
/// so the other methods are placeholders that only hold their slots.
#[allow(non_snake_case)] // the method names are Windows' own
mod policy_config {
    use windows::Win32::Media::Audio::ERole;
    use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
    use windows::core::{GUID, HRESULT, HSTRING, IUnknown, IUnknown_Vtbl, PCWSTR, interface};

    #[interface("f8679f50-850a-41cf-9c72-430f290290c8")]
    unsafe trait IPolicyConfig: IUnknown {
        fn GetMixFormat(&self) -> HRESULT;
        fn GetDeviceFormat(&self) -> HRESULT;
        fn ResetDeviceFormat(&self) -> HRESULT;
        fn SetDeviceFormat(&self) -> HRESULT;
        fn GetProcessingPeriod(&self) -> HRESULT;
        fn SetProcessingPeriod(&self) -> HRESULT;
        fn GetShareMode(&self) -> HRESULT;
        fn SetShareMode(&self) -> HRESULT;
        fn GetPropertyValue(&self) -> HRESULT;
        fn SetPropertyValue(&self) -> HRESULT;
        fn SetDefaultEndpoint(&self, device_id: PCWSTR, role: ERole) -> HRESULT;
        fn SetEndpointVisibility(&self) -> HRESULT;
    }
    const CLSID_POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

    /// Makes `id` the default endpoint for `role`, as the Sound settings do.
    pub fn set_default_endpoint(id: &str, role: ERole) -> windows::core::Result<()> {
        unsafe {
            let policy: IPolicyConfig = CoCreateInstance(&CLSID_POLICY_CONFIG_CLIENT, None, CLSCTX_ALL)?;
            let id = HSTRING::from(id);
            policy.SetDefaultEndpoint(PCWSTR(id.as_ptr()), role).ok()
        }
    }
}

/// KSPROPERTY as the driver expects it (KSIDENTIFIER is a union in the bindings).
#[repr(C)]
struct KsProperty {
    set: GUID,
    id: u32,
    flags: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Stereo,
    HandsFree,
}

#[derive(Clone, Debug)]
pub struct Filter {
    pub id: String,
    pub kind: Kind,
    pub endpoints: Vec<String>,
}

/// A paired Bluetooth device that has audio endpoints.
#[derive(Clone, Debug)]
pub struct Headset {
    pub name: String,
    pub address: u64,
    pub container: Option<GUID>,
    pub vid: Option<u16>,
    pub pid: Option<u16>,
    pub filters: Vec<Filter>,
}

impl Headset {
    pub fn is_apple(&self) -> bool {
        self.vid == Some(APPLE_VID)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// Bluetooth (ACL) link; None when the radio cannot tell.
    pub link: Option<bool>,
    pub stereo: bool,
    pub hands_free: bool,
}

/// An active microphone.
#[derive(Clone, Debug)]
pub struct Microphone {
    pub id: String,
    pub name: String,
    /// Belongs to a paired Bluetooth device: a headset's hands-free microphone.
    pub bluetooth: bool,
    /// How good a stand-in it is for a headset's microphone: built-in
    /// microphone arrays first, virtual (software) devices last.
    pub rank: u8,
}

#[derive(Debug)]
pub enum ConnectError {
    /// No driver filter accepted the reconnect command.
    NotSupported,
    /// The command was accepted but no audio endpoint came up in time.
    Timeout,
    Windows(windows::core::Error),
}

impl From<windows::core::Error> for ConnectError {
    fn from(e: windows::core::Error) -> Self {
        ConnectError::Windows(e)
    }
}

struct EndpointInfo {
    container: Option<GUID>,
    interface_name: Option<String>,
    filter_id: Option<String>,
    filter_address: u64,
    kind: Kind,
}

/// Per-thread handle on the audio stack (COM objects are not Send).
/// COM must already be initialized on the calling thread.
pub struct AudioStack {
    enumerator: IMMDeviceEnumerator,
    radio: Option<HANDLE>,
    cache: HashMap<String, EndpointInfo>,
}

impl Drop for AudioStack {
    fn drop(&mut self) {
        if let Some(radio) = self.radio.take() {
            unsafe {
                let _ = CloseHandle(radio);
            }
        }
    }
}

impl AudioStack {
    pub fn new() -> windows::core::Result<Self> {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        Ok(Self { enumerator, radio: open_radio(), cache: HashMap::new() })
    }

    /// Groups every audio endpoint under the paired Bluetooth device whose
    /// device container it shares, whatever driver the endpoint hangs off
    /// (bthenum, bthhfenum, or a vendor offload stack).
    pub fn discover(&mut self) -> windows::core::Result<Vec<Headset>> {
        let mut headsets = paired_devices();
        let endpoints = self.endpoints(DEVICE_STATEMASK_ALL)?;
        for id in endpoints {
            let info = &self.cache[&id];
            let Some(filter_id) = info.filter_id.clone() else { continue };
            let owner = headsets.iter_mut().find(|h| match (h.container, info.container) {
                (Some(a), Some(b)) => a == b,
                _ => info.filter_address != 0 && info.filter_address == h.address,
            });
            let Some(headset) = owner else { continue };
            if headset.name.is_empty() {
                if let Some(n) = &info.interface_name {
                    headset.name = n.clone();
                }
            }
            match headset.filters.iter_mut().find(|f| f.id.eq_ignore_ascii_case(&filter_id)) {
                Some(f) => f.endpoints.push(id),
                None => headset.filters.push(Filter { id: filter_id, kind: info.kind, endpoints: vec![id] }),
            }
        }
        headsets.retain(|h| !h.filters.is_empty());
        Ok(headsets)
    }

    /// Current state, read from the active endpoints so that endpoints created
    /// after discovery (offload stacks create new ones per connection) count too.
    pub fn status(&mut self, headset: &Headset) -> windows::core::Result<Status> {
        let mut status = Status { link: self.link(headset.address), ..Default::default() };
        for id in self.endpoints(DEVICE_STATE_ACTIVE.0)? {
            let info = &self.cache[&id];
            let belongs = match (headset.container, info.container) {
                (Some(a), Some(b)) => a == b,
                _ => info.filter_address != 0 && info.filter_address == headset.address,
            };
            if belongs {
                match info.kind {
                    Kind::Stereo => status.stereo = true,
                    Kind::HandsFree => status.hands_free = true,
                }
            }
        }
        Ok(status)
    }

    /// Connects and waits until stereo audio is usable; returns how long that took.
    pub fn connect(&mut self, headset: &Headset, timeout: Duration) -> Result<Duration, ConnectError> {
        let started = Instant::now();
        let headset = self.refresh(headset)?;
        if self.status(&headset)?.stereo {
            return Ok(Duration::ZERO);
        }
        log(format!("connect {}: {} filters", headset.name, headset.filters.len()));
        if self.kick(&headset, started) == 0 {
            return Err(ConnectError::NotSupported);
        }
        // The headset may be setting up a connection of its own (it pages its
        // last host when the case opens), which can swallow the first commands;
        // repeat them as soon as the link is up, then periodically, until stereo
        // is up. In the log that motivated this, the link was up at 0.4 s, stereo
        // stalled until a retry at 3.0 s and was ready 0.8 s after it.
        let mut last_kick = Instant::now();
        let mut last = Status::default();
        while started.elapsed() < timeout {
            let now = self.status(&headset)?;
            let link_came_up = now.link == Some(true) && last.link == Some(false);
            if now != last {
                log(format!("  +{} ms {:?}", started.elapsed().as_millis(), now));
                last = now;
            }
            if now.stereo {
                return Ok(started.elapsed());
            }
            if link_came_up || last_kick.elapsed() >= RETRY_INTERVAL {
                let headset = self.refresh(&headset)?;
                self.kick(&headset, started);
                last_kick = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        log(format!("  +{} ms timed out", started.elapsed().as_millis()));
        Err(ConnectError::Timeout)
    }

    /// Sends the reconnect one-shot to every filter, stereo first; filters that
    /// are stale or refuse the command are expected. Returns how many accepted.
    fn kick(&self, headset: &Headset, started: Instant) -> usize {
        let mut filters: Vec<&Filter> = headset.filters.iter().collect();
        filters.sort_by_key(|f| f.kind == Kind::HandsFree);
        let mut accepted = 0;
        for f in filters {
            let result = self.one_shot(&f.id, KSPROPERTY_ONESHOT_RECONNECT);
            log(format!(
                "  +{} ms reconnect {:?} via {} -> {}",
                started.elapsed().as_millis(),
                f.kind,
                origin(&f.id),
                match &result {
                    Ok(()) => "OK".to_string(),
                    Err(e) => format!("{:#010X}", e.code().0),
                }
            ));
            accepted += result.is_ok() as usize;
        }
        accepted
    }

    /// Drops the Bluetooth link; falls back to the audio driver's one-shot
    /// disconnect when the radio cannot be reached.
    pub fn disconnect(&mut self, headset: &Headset) -> windows::core::Result<()> {
        if let Some(radio) = self.radio {
            let address = headset.address;
            let mut returned = 0u32;
            let dropped = unsafe {
                DeviceIoControl(
                    radio,
                    IOCTL_BTH_DISCONNECT_DEVICE,
                    Some(&address as *const u64 as *const _),
                    size_of::<u64>() as u32,
                    None,
                    0,
                    Some(&mut returned),
                    None,
                )
            };
            if dropped.is_ok() {
                return Ok(());
            }
        }
        let headset = self.refresh(headset)?;
        let mut result = Ok(());
        for f in &headset.filters {
            if let Err(e) = self.one_shot(&f.id, KSPROPERTY_ONESHOT_DISCONNECT) {
                result = Err(e);
            }
        }
        result
    }

    fn refresh(&mut self, headset: &Headset) -> windows::core::Result<Headset> {
        Ok(self
            .discover()?
            .into_iter()
            .find(|h| h.address == headset.address)
            .unwrap_or_else(|| headset.clone()))
    }

    fn link(&self, address: u64) -> Option<bool> {
        let radio = self.radio?;
        let mut info = BLUETOOTH_DEVICE_INFO {
            dwSize: size_of::<BLUETOOTH_DEVICE_INFO>() as u32,
            ..Default::default()
        };
        info.Address.Anonymous.ullLong = address;
        (unsafe { BluetoothGetDeviceInfo(Some(radio), &mut info) } == 0).then(|| info.fConnected.as_bool())
    }

    fn one_shot(&self, filter_id: &str, property: u32) -> windows::core::Result<()> {
        unsafe {
            let device = self.enumerator.GetDevice(&HSTRING::from(filter_id))?;
            let ks: IKsControl = device.Activate(CLSCTX_ALL, None)?;
            let request = KsProperty { set: KSPROPSETID_BT_AUDIO, id: property, flags: KSPROPERTY_TYPE_GET };
            let mut returned = 0u32;
            ks.KsProperty(
                &request as *const KsProperty as *const KSIDENTIFIER,
                size_of::<KsProperty>() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
            )
        }
    }

    /// Endpoint ids in the given state mask; fills the per-endpoint cache.
    fn endpoints(&mut self, state_mask: u32) -> windows::core::Result<Vec<String>> {
        let mut ids = Vec::new();
        unsafe {
            let collection = self
                .enumerator
                .EnumAudioEndpoints(eAll, windows::Win32::Media::Audio::DEVICE_STATE(state_mask))?;
            for i in 0..collection.GetCount()? {
                let endpoint = collection.Item(i)?;
                let id = take_pwstr(endpoint.GetId()?);
                if !self.cache.contains_key(&id) {
                    self.cache.insert(id.clone(), read_endpoint(&endpoint));
                }
                ids.push(id);
            }
        }
        Ok(ids)
    }

    /// Every active microphone, in Windows' order.
    pub fn microphones(&mut self) -> windows::core::Result<Vec<Microphone>> {
        let bluetooth: HashSet<String> =
            self.discover()?.into_iter().flat_map(|h| h.filters).flat_map(|f| f.endpoints).collect();
        let mut mics = Vec::new();
        unsafe {
            let collection = self.enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
            for i in 0..collection.GetCount()? {
                let endpoint = collection.Item(i)?;
                let id = take_pwstr(endpoint.GetId()?);
                let store = endpoint.OpenPropertyStore(STGM_READ).ok();
                let get = |key: &PROPERTYKEY| store.as_ref().and_then(|s| prop_string(s, key));
                let virtual_device = get(&PKEY_DEVICE_ENUMERATOR_NAME).is_some_and(|e| e.eq_ignore_ascii_case("ROOT"));
                let array = get(&PKEY_AUDIO_ENDPOINT_JACK_SUBTYPE).is_some_and(|j| j.eq_ignore_ascii_case(MICROPHONE_ARRAY));
                mics.push(Microphone {
                    name: get(&PKEY_DEVICE_FRIENDLY_NAME).unwrap_or_else(|| id.clone()),
                    bluetooth: bluetooth.contains(&id),
                    rank: 2 * !virtual_device as u8 + array as u8,
                    id,
                });
            }
        }
        Ok(mics)
    }

    /// Whether the endpoint is there and working now.
    pub fn is_active(&self, id: &str) -> bool {
        unsafe { self.enumerator.GetDevice(&HSTRING::from(id)).and_then(|d| d.GetState()) }.is_ok_and(|s| s == DEVICE_STATE_ACTIVE)
    }

    /// An endpoint's name for the log, or its id when it has none.
    pub fn endpoint_name(&self, id: &str) -> String {
        let store = unsafe { self.enumerator.GetDevice(&HSTRING::from(id)).and_then(|d| d.OpenPropertyStore(STGM_READ)) };
        store.ok().and_then(|s| prop_string(&s, &PKEY_DEVICE_FRIENDLY_NAME)).unwrap_or_else(|| id.to_string())
    }

    /// The default microphone for `role`.
    pub fn default_microphone(&self, role: ERole) -> Option<String> {
        unsafe { self.enumerator.GetDefaultAudioEndpoint(eCapture, role).and_then(|d| d.GetId()) }.ok().map(take_pwstr)
    }

    /// Makes `id` the default microphone for `role`, as the Sound settings do.
    pub fn set_default_microphone(&self, id: &str, role: ERole) -> windows::core::Result<()> {
        policy_config::set_default_endpoint(id, role)
    }

    /// Whether any endpoint of the filter still exists (used by diagnostics).
    #[allow(dead_code)]
    pub fn filter_is_present(&self, filter: &Filter) -> bool {
        filter.endpoints.iter().any(|id| unsafe {
            self.enumerator
                .GetDevice(&HSTRING::from(id.as_str()))
                .and_then(|d| d.GetState())
                .map(|s| s != DEVICE_STATE_NOTPRESENT)
                .unwrap_or(false)
        })
    }
}

fn read_endpoint(endpoint: &IMMDevice) -> EndpointInfo {
    let store = unsafe { endpoint.OpenPropertyStore(STGM_READ) }.ok();
    let interface_name = store.as_ref().and_then(|s| prop_string(s, &PKEY_DEVICE_INTERFACE_FRIENDLY_NAME));
    let container = store.as_ref().and_then(|s| prop_guid(s, &PKEY_DEVICE_CONTAINER_ID));
    let capture = endpoint
        .cast::<IMMEndpoint>()
        .and_then(|e| unsafe { e.GetDataFlow() })
        .map(|f| f == eCapture)
        .unwrap_or(false);
    let filter_id = filter_of(endpoint);
    let lower = filter_id.as_deref().unwrap_or("").to_ascii_lowercase();

    // bthenum A2DP ({0000110b} = AudioSink) is stereo and bthhfenum is
    // hands-free. Offload stacks give no such hint: there the microphone and
    // endpoints named "... Hands-Free" are hands-free, everything else stereo.
    let kind = if lower.contains("{0000110b-") {
        Kind::Stereo
    } else if lower.contains("bthhfenum")
        || capture
        || interface_name.as_deref().is_some_and(|n| n.contains("Hands-Free"))
    {
        Kind::HandsFree
    } else {
        Kind::Stereo
    };
    EndpointInfo {
        container,
        interface_name,
        filter_address: address_in(&lower),
        filter_id,
        kind,
    }
}

/// Device id of the kernel-streaming filter the endpoint is connected to.
fn filter_of(endpoint: &IMMDevice) -> Option<String> {
    unsafe {
        let topology: IDeviceTopology = endpoint.Activate(CLSCTX_ALL, None).ok()?;
        for i in 0..topology.GetConnectorCount().ok()? {
            let connector: IConnector = topology.GetConnector(i).ok()?;
            if let Ok(id) = connector.GetDeviceIdConnectedTo() {
                let id = take_pwstr(id);
                if !id.is_empty() {
                    return Some(id);
                }
            }
        }
    }
    None
}

/// Bus enumerator of a filter id ("bthenum", "intelaudio", ...), for logs.
fn origin(filter_id: &str) -> &str {
    let rest = filter_id.split_once(r"\\?\").map_or(filter_id, |(_, r)| r);
    rest.split('#').next().unwrap_or(rest)
}

/// Bluetooth address embedded in a bthenum id ("...&0123456789ab_c00000000...").
fn address_in(lower_id: &str) -> u64 {
    lower_id
        .match_indices("_c00000000")
        .find_map(|(i, _)| {
            let hex = lower_id.get(i.checked_sub(12)?..i)?;
            (lower_id.as_bytes().get(i.checked_sub(13)?) == Some(&b'&'))
                .then(|| u64::from_str_radix(hex, 16).ok())
                .flatten()
        })
        .unwrap_or(0)
}

/// Paired classic Bluetooth devices (BTHENUM\DEV_xxxxxxxxxxxx) with their
/// container ids and, from their service nodes, vendor / product ids.
fn paired_devices() -> Vec<Headset> {
    let ids = device_ids("BTHENUM");
    let mut devices: Vec<Headset> = ids
        .iter()
        .filter_map(|id| {
            let rest = id.get(..12)?.eq_ignore_ascii_case("BTHENUM\\DEV_").then(|| &id[12..])?;
            let address = u64::from_str_radix(rest.get(..12)?, 16).ok()?;
            Some(Headset {
                name: devnode_string(id, &DEVPKEY_Device_FriendlyName).unwrap_or_default(),
                address,
                container: devnode_guid(id, &DEVPKEY_Device_ContainerId),
                vid: None,
                pid: None,
                filters: Vec::new(),
            })
        })
        .collect();
    // Service nodes look like BTHENUM\{uuid}_VID&0001004C_PID&2027\7&...&0123456789AB_C00000000
    for id in &ids {
        let upper = id.to_ascii_uppercase();
        let (Some(v), Some(p)) = (upper.find("_VID&"), upper.find("_PID&")) else { continue };
        let vid = upper.get(v + 9..v + 13).and_then(|s| u16::from_str_radix(s, 16).ok());
        let pid = upper.get(p + 5..p + 9).and_then(|s| u16::from_str_radix(s, 16).ok());
        let address = address_in(&upper.to_ascii_lowercase());
        if let Some(d) = devices.iter_mut().find(|d| d.address == address && address != 0) {
            d.vid = vid;
            d.pid = pid;
        }
    }
    devices
}

fn device_ids(enumerator: &str) -> Vec<String> {
    let filter = HSTRING::from(enumerator);
    unsafe {
        let mut len = 0u32;
        if CM_Get_Device_ID_List_SizeW(&mut len, &filter, CM_GETIDLIST_FILTER_ENUMERATOR) != CR_SUCCESS || len == 0 {
            return Vec::new();
        }
        let mut buffer = vec![0u16; len as usize];
        if CM_Get_Device_ID_ListW(&filter, &mut buffer, CM_GETIDLIST_FILTER_ENUMERATOR) != CR_SUCCESS {
            return Vec::new();
        }
        buffer
            .split(|&c| c == 0)
            .filter(|s| !s.is_empty())
            .map(String::from_utf16_lossy)
            .collect()
    }
}

fn devnode_property(id: &str, key: &DEVPROPKEY, expected: DEVPROPTYPE) -> Option<Vec<u8>> {
    unsafe {
        let mut inst = 0u32;
        if CM_Locate_DevNodeW(&mut inst, &HSTRING::from(id), CM_LOCATE_DEVNODE_PHANTOM) != CR_SUCCESS {
            return None;
        }
        let mut kind = DEVPROPTYPE::default();
        let mut size = 0u32;
        let _ = CM_Get_DevNode_PropertyW(inst, key, &mut kind, None, &mut size, 0);
        if size == 0 {
            return None;
        }
        let mut buffer = vec![0u8; size as usize];
        let ok = CM_Get_DevNode_PropertyW(inst, key, &mut kind, Some(buffer.as_mut_ptr()), &mut size, 0);
        (ok == CR_SUCCESS && kind == expected).then_some(buffer)
    }
}

fn devnode_string(id: &str, key: &DEVPROPKEY) -> Option<String> {
    let bytes = devnode_property(id, key, DEVPROP_TYPE_STRING)?;
    let wide: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    Some(String::from_utf16_lossy(&wide).trim_end_matches('\0').to_string())
}

fn devnode_guid(id: &str, key: &DEVPROPKEY) -> Option<GUID> {
    let b = devnode_property(id, key, DEVPROP_TYPE_GUID)?;
    (b.len() >= 16).then(|| {
        GUID::from_values(
            u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            u16::from_le_bytes([b[4], b[5]]),
            u16::from_le_bytes([b[6], b[7]]),
            [b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]],
        )
    })
}

fn prop_string(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    unsafe {
        let value = store.GetValue(key).ok()?;
        PropVariantToStringAlloc(&value).ok().map(take_pwstr)
    }
}

fn prop_guid(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<GUID> {
    unsafe {
        let value = store.GetValue(key).ok()?;
        PropVariantToGUID(&value).ok()
    }
}

/// Copies a CoTaskMem-allocated string and frees it.
fn take_pwstr(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe {
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

fn open_radio() -> Option<HANDLE> {
    let params = BLUETOOTH_FIND_RADIO_PARAMS { dwSize: size_of::<BLUETOOTH_FIND_RADIO_PARAMS>() as u32 };
    let mut radio = HANDLE::default();
    unsafe {
        let find = BluetoothFindFirstRadio(&params, &mut radio).ok()?;
        let _ = BluetoothFindRadioClose(find);
    }
    (!radio.is_invalid()).then_some(radio)
}

#[cfg(test)]
mod tests {
    use super::address_in;

    #[test]
    fn address_from_bthenum_id() {
        let id = r"{2}.\\?\bthenum#{0000110b-0000-1000-8000-00805f9b34fb}_vid&0001004c_pid&2027#7&169fe51&2&0123456789ab_c00000000#{6994ad04}\src";
        assert_eq!(address_in(id), 0x0123456789ab);
        assert_eq!(address_in(r"{2}.\\?\intelaudio#ctlr_dev_51ca#5&1f865b95&0&0000#{6994ad04}\x"), 0);
    }
}
