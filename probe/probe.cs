// QuickPods probe: measures how fast Windows can connect a paired Bluetooth
// headset (AirPods etc.) when the connection is triggered directly through the
// audio driver (KSPROPSETID_BtAudio one-shot reconnect, the same mechanism the
// open-source ToothTray uses) instead of through the Settings app.
//
// Built by build.cmd with the C# 5 compiler that ships with .NET Framework 4.x,
// so that nothing has to be installed. Keep this file within C# 5 syntax
// (no string interpolation, no ?. operator, no out var).

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.Linq;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.RegularExpressions;
using System.Threading;

namespace QuickPods.Probe
{
    // ---------------------------------------------------------------------
    // Core Audio / device topology / kernel streaming COM interop
    // ---------------------------------------------------------------------

    [ComImport, Guid("BCDE0395-E52F-467C-8E3D-C4579291692E")]
    class MMDeviceEnumeratorCoClass { }

    [ComImport, Guid("A95664D2-9614-4F35-A746-DE8DB63617E6"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IMMDeviceEnumerator
    {
        void EnumAudioEndpoints(int dataFlow, uint stateMask, out IMMDeviceCollection devices);
        void GetDefaultAudioEndpoint(int dataFlow, int role, out IMMDevice endpoint);
        void GetDevice([MarshalAs(UnmanagedType.LPWStr)] string id, out IMMDevice device);
        void RegisterEndpointNotificationCallback(IntPtr client);
        void UnregisterEndpointNotificationCallback(IntPtr client);
    }

    [ComImport, Guid("0BD7A1BE-7A1A-44DB-8397-CC5392387B5E"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IMMDeviceCollection
    {
        void GetCount(out uint count);
        void Item(uint index, out IMMDevice device);
    }

    [ComImport, Guid("D666063F-1587-4E43-81F1-B948E807363F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IMMDevice
    {
        void Activate([In] ref Guid iid, uint clsCtx, IntPtr activationParams, [MarshalAs(UnmanagedType.IUnknown)] out object instance);
        void OpenPropertyStore(uint access, out IPropertyStore store);
        void GetId([MarshalAs(UnmanagedType.LPWStr)] out string id);
        void GetState(out uint state);
    }

    [ComImport, Guid("1BE09788-6894-4089-8586-9A2A6C265AC5"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IMMEndpoint
    {
        void GetDataFlow(out int flow);
    }

    [StructLayout(LayoutKind.Sequential)]
    struct PropertyKey
    {
        public Guid FormatId;
        public uint PropertyId;
        public PropertyKey(string formatId, uint propertyId)
        {
            FormatId = new Guid(formatId);
            PropertyId = propertyId;
        }
    }

    // Only the fields this probe reads; sized for the 64-bit PROPVARIANT (24 bytes),
    // which is also large enough for the 32-bit one.
    [StructLayout(LayoutKind.Explicit, Size = 24)]
    struct PropVariant
    {
        [FieldOffset(0)] public ushort VarType;
        [FieldOffset(8)] public IntPtr Pointer;
    }

    [ComImport, Guid("886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IPropertyStore
    {
        void GetCount(out uint count);
        void GetAt(uint index, out PropertyKey key);
        void GetValue([In] ref PropertyKey key, out PropVariant value);
        void SetValue([In] ref PropertyKey key, [In] ref PropVariant value);
        void Commit();
    }

    [ComImport, Guid("2A07407E-6497-4A18-9787-32F79BD0D98F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IDeviceTopology
    {
        void GetConnectorCount(out uint count);
        void GetConnector(uint index, out IConnector connector);
        void GetSubunitCount(out uint count);
        void GetSubunit(uint index, [MarshalAs(UnmanagedType.IUnknown)] out object subunit);
        void GetPartById(uint id, [MarshalAs(UnmanagedType.IUnknown)] out object part);
        void GetDeviceId([MarshalAs(UnmanagedType.LPWStr)] out string id);
        void GetSignalPath(IntPtr from, IntPtr to, [MarshalAs(UnmanagedType.Bool)] bool rejectMixedPaths, out IntPtr parts);
    }

    [ComImport, Guid("9C2C4058-23F5-41DE-877A-DF3AF236A09E"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IConnector
    {
        // Vtable order matters, names do not: GetType is renamed to avoid hiding object.GetType.
        void GetConnectorType(out int type);
        void GetDataFlow(out int flow);
        void ConnectTo(IntPtr connectTo);
        void Disconnect();
        void IsConnected([MarshalAs(UnmanagedType.Bool)] out bool connected);
        void GetConnectedTo(out IntPtr connectedTo);
        void GetConnectorIdConnectedTo([MarshalAs(UnmanagedType.LPWStr)] out string id);
        void GetDeviceIdConnectedTo([MarshalAs(UnmanagedType.LPWStr)] out string id);
    }

    [StructLayout(LayoutKind.Sequential)]
    struct KsIdentifier
    {
        public Guid Set;
        public uint Id;
        public uint Flags;
    }

    [ComImport, Guid("28F54685-06FD-11D2-B27A-00A0C9223196"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IKsControl
    {
        [PreserveSig] int KsProperty([In] ref KsIdentifier property, uint propertyLength, IntPtr propertyData, uint dataLength, out uint bytesReturned);
        [PreserveSig] int KsMethod(IntPtr method, uint methodLength, IntPtr methodData, uint dataLength, out uint bytesReturned);
        [PreserveSig] int KsEvent(IntPtr ev, uint eventLength, IntPtr eventData, uint dataLength, out uint bytesReturned);
    }

    static class NativeMethods
    {
        [DllImport("ole32.dll")]
        public static extern int PropVariantClear(ref PropVariant pvar);

        [DllImport("kernel32.dll")]
        public static extern bool CloseHandle(IntPtr handle);
    }

    // ---------------------------------------------------------------------
    // Configuration Manager: paired Bluetooth devices and their containers
    // ---------------------------------------------------------------------

    static class CfgMgr
    {
        const uint CM_GETIDLIST_FILTER_ENUMERATOR = 0x1;
        const uint CM_LOCATE_DEVNODE_PHANTOM = 0x1;
        const uint DEVPROP_TYPE_GUID = 0x0D;
        const uint DEVPROP_TYPE_STRING = 0x12;

        [DllImport("cfgmgr32.dll", CharSet = CharSet.Unicode)]
        static extern int CM_Get_Device_ID_List_SizeW(out uint length, string filter, uint flags);

        [DllImport("cfgmgr32.dll", CharSet = CharSet.Unicode)]
        static extern int CM_Get_Device_ID_ListW(string filter, [Out] char[] buffer, uint length, uint flags);

        [DllImport("cfgmgr32.dll", CharSet = CharSet.Unicode)]
        static extern int CM_Locate_DevNodeW(out uint devInst, string deviceId, uint flags);

        [DllImport("cfgmgr32.dll", CharSet = CharSet.Unicode)]
        static extern int CM_Get_DevNode_PropertyW(uint devInst, [In] ref PropertyKey key, out uint type, [Out] byte[] buffer, ref uint size, uint flags);

        public static string[] DeviceIds(string enumeratorName)
        {
            uint length;
            if (CM_Get_Device_ID_List_SizeW(out length, enumeratorName, CM_GETIDLIST_FILTER_ENUMERATOR) != 0 || length == 0)
                return new string[0];
            var buffer = new char[length];
            if (CM_Get_Device_ID_ListW(enumeratorName, buffer, length, CM_GETIDLIST_FILTER_ENUMERATOR) != 0)
                return new string[0];
            return new string(buffer).Split(new[] { '\0' }, StringSplitOptions.RemoveEmptyEntries);
        }

        static byte[] Property(string deviceId, PropertyKey key, uint expectedType)
        {
            uint inst;
            if (CM_Locate_DevNodeW(out inst, deviceId, CM_LOCATE_DEVNODE_PHANTOM) != 0) return null;
            uint type, size = 0;
            CM_Get_DevNode_PropertyW(inst, ref key, out type, null, ref size, 0);   // asks for the size
            if (size == 0) return null;
            var buffer = new byte[size];
            if (CM_Get_DevNode_PropertyW(inst, ref key, out type, buffer, ref size, 0) != 0 || type != expectedType)
                return null;
            return buffer;
        }

        public static string StringProperty(string deviceId, PropertyKey key)
        {
            byte[] b = Property(deviceId, key, DEVPROP_TYPE_STRING);
            return b == null ? null : Encoding.Unicode.GetString(b).TrimEnd('\0');
        }

        public static Guid? GuidProperty(string deviceId, PropertyKey key)
        {
            byte[] b = Property(deviceId, key, DEVPROP_TYPE_GUID);
            return b == null || b.Length < 16 ? (Guid?)null : new Guid(b.Take(16).ToArray());
        }
    }

    // ---------------------------------------------------------------------
    // Classic Bluetooth API (bthprops.cpl), used only to observe the ACL link
    // ---------------------------------------------------------------------

    static class Bth
    {
        [StructLayout(LayoutKind.Sequential)]
        public struct FindRadioParams { public uint dwSize; }

        [StructLayout(LayoutKind.Sequential)]
        public struct SystemTime { public ushort Year, Month, DayOfWeek, Day, Hour, Minute, Second, Milliseconds; }

        [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
        public struct DeviceInfo
        {
            public uint dwSize;
            public ulong Address;
            public uint ulClassofDevice;
            public bool fConnected;     // BOOL (4 bytes) under default struct marshaling
            public bool fRemembered;
            public bool fAuthenticated;
            public SystemTime stLastSeen;
            public SystemTime stLastUsed;
            [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 248)] public string szName;
        }

        [DllImport("bthprops.cpl", SetLastError = true)]
        public static extern IntPtr BluetoothFindFirstRadio(ref FindRadioParams p, out IntPtr radio);

        [DllImport("bthprops.cpl", SetLastError = true)]
        public static extern bool BluetoothFindRadioClose(IntPtr find);

        [DllImport("bthprops.cpl")]
        public static extern uint BluetoothGetDeviceInfo(IntPtr radio, ref DeviceInfo info);

        // CTL_CODE(FILE_DEVICE_BLUETOOTH, 0x03, METHOD_BUFFERED, FILE_ANY_ACCESS) from bthioctl.h.
        public const uint IOCTL_BTH_DISCONNECT_DEVICE = 0x41000C;

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool DeviceIoControl(IntPtr device, uint code, ref ulong input, uint inputSize,
            IntPtr output, uint outputSize, out uint returned, IntPtr overlapped);
    }

    sealed class BtRadio : IDisposable
    {
        IntPtr radio;

        public BtRadio()
        {
            try
            {
                var p = new Bth.FindRadioParams();
                p.dwSize = (uint)Marshal.SizeOf(typeof(Bth.FindRadioParams));
                IntPtr handle;
                IntPtr find = Bth.BluetoothFindFirstRadio(ref p, out handle);
                if (find != IntPtr.Zero)
                {
                    radio = handle;
                    Bth.BluetoothFindRadioClose(find);
                }
            }
            catch (DllNotFoundException) { }
            catch (EntryPointNotFoundException) { }
        }

        public bool Available { get { return radio != IntPtr.Zero; } }

        // null = unknown (no radio, or the device is not known to the radio).
        public bool? IsConnected(ulong address)
        {
            if (!Available || address == 0) return null;
            var info = new Bth.DeviceInfo();
            info.dwSize = (uint)Marshal.SizeOf(typeof(Bth.DeviceInfo));
            info.Address = address;
            if (Bth.BluetoothGetDeviceInfo(radio, ref info) != 0) return null;
            return info.fConnected;
        }

        // Drops the whole ACL link, which closes every profile at once. Works even
        // where the audio driver rejects the KS one-shot disconnect. Returns a Win32 error code.
        public int DisconnectAcl(ulong address)
        {
            if (!Available) return 1167;   // ERROR_DEVICE_NOT_CONNECTED
            uint returned;
            bool ok = Bth.DeviceIoControl(radio, Bth.IOCTL_BTH_DISCONNECT_DEVICE, ref address, 8,
                IntPtr.Zero, 0, out returned, IntPtr.Zero);
            return ok ? 0 : Marshal.GetLastWin32Error();
        }

        public void Dispose()
        {
            if (radio != IntPtr.Zero)
            {
                NativeMethods.CloseHandle(radio);
                radio = IntPtr.Zero;
            }
        }
    }

    // ---------------------------------------------------------------------
    // Model of what the audio stack exposes for one Bluetooth headset
    // ---------------------------------------------------------------------

    // Stereo = A2DP, or the stereo endpoint of a vendor offload stack (e.g. Intel
    // Smart Sound Bluetooth offload, where the endpoint hangs off the audio DSP
    // driver instead of bthenum). HandsFree = HFP render or microphone.
    enum ProfileKind { Stereo, HandsFree }

    sealed class EndpointInfo
    {
        public string Id;
        public string Name;
        public string InterfaceName;
        public int Flow;          // 0 = render, 1 = capture
        public Guid? Container;
        public string FilterId;   // KS filter the endpoint hangs off; null if unknown
        public ulong FilterAddress;
        public ProfileKind Kind;
    }

    sealed class KsFilter
    {
        public string Id;
        public ProfileKind Kind;
        public List<EndpointInfo> Endpoints = new List<EndpointInfo>();
    }

    sealed class BtAudioDevice
    {
        public string Name;
        public Guid? Container;
        public ulong Address;
        public int Vid = -1;
        public int Pid = -1;
        public List<KsFilter> Filters = new List<KsFilter>();

        public bool IsApple
        {
            get
            {
                if (Vid == 0x004C) return true;
                string n = Name ?? "";
                return n.IndexOf("AirPods", StringComparison.OrdinalIgnoreCase) >= 0
                    || n.IndexOf("Beats", StringComparison.OrdinalIgnoreCase) >= 0;
            }
        }

        public bool Has(ProfileKind kind) { return Filters.Any(f => f.Kind == kind); }
    }

    sealed class Snapshot
    {
        public bool? Acl;
        public bool? Stereo;
        public bool? HandsFree;

        // Audio is usable once a stereo endpoint is active; a hands-free-only
        // device counts as ready when its hands-free endpoint is.
        public bool AudioReady { get { return Stereo.HasValue ? Stereo.Value : HandsFree == true; } }

        public bool AnyAudio { get { return Stereo == true || HandsFree == true; } }
    }

    sealed class ConnectResult
    {
        public long ReadyMs = -1;
    }

    // ---------------------------------------------------------------------
    // Probe
    // ---------------------------------------------------------------------

    sealed class Probe : IDisposable
    {
        const uint DEVICE_STATE_ACTIVE = 0x1;
        const uint DEVICE_STATE_NOTPRESENT = 0x4;
        const uint DEVICE_STATEMASK_ALL = 0xF;
        const int E_DATAFLOW_ALL = 2;
        const uint STGM_READ = 0;
        const uint CLSCTX_ALL = 0x17;
        const uint KSPROPERTY_TYPE_GET = 0x1;
        const uint KSPROPERTY_ONESHOT_RECONNECT = 0;
        const uint KSPROPERTY_ONESHOT_DISCONNECT = 1;
        const int PollIntervalMs = 15;

        static readonly Guid KSPROPSETID_BtAudio = new Guid("7FA06C40-B8F6-4C7E-8556-E8C33A12E54D");
        static readonly Guid IID_IDeviceTopology = new Guid("2A07407E-6497-4A18-9787-32F79BD0D98F");
        static readonly Guid IID_IKsControl = new Guid("28F54685-06FD-11D2-B27A-00A0C9223196");

        static readonly PropertyKey PKEY_Device_FriendlyName = new PropertyKey("A45C254E-DF1C-4EFD-8020-67D146A850E0", 14);
        static readonly PropertyKey PKEY_DeviceInterface_FriendlyName = new PropertyKey("026E516E-B814-414B-83CD-856D6FEF4822", 2);
        static readonly PropertyKey PKEY_Device_ContainerId = new PropertyKey("8C7ED206-3F8A-4827-B3AB-AE9E1FAEFC6C", 2);

        static readonly Regex FilterAddressRx = new Regex(@"&([0-9a-f]{12})_c[0-9a-f]{8}", RegexOptions.Compiled | RegexOptions.IgnoreCase);
        static readonly Regex BtDeviceRx = new Regex(@"^BTHENUM\\DEV_([0-9A-F]{12})\\", RegexOptions.Compiled | RegexOptions.IgnoreCase);
        static readonly Regex BtServiceRx = new Regex(@"_VID&([0-9A-F]{8})_PID&([0-9A-F]{4})\\.*&([0-9A-F]{12})_C", RegexOptions.Compiled | RegexOptions.IgnoreCase);

        readonly IMMDeviceEnumerator enumerator;
        readonly BtRadio radio;
        readonly Dictionary<string, EndpointInfo> endpointCache = new Dictionary<string, EndpointInfo>(StringComparer.OrdinalIgnoreCase);

        public Probe()
        {
            enumerator = (IMMDeviceEnumerator)new MMDeviceEnumeratorCoClass();
            radio = new BtRadio();
        }

        public bool RadioAvailable { get { return radio.Available; } }

        public void Dispose() { radio.Dispose(); }

        // ---- discovery ----

        // Groups every audio endpoint under the paired Bluetooth device whose
        // device container it shares, whatever driver the endpoint hangs off.
        public List<BtAudioDevice> Discover()
        {
            var devices = new List<BtAudioDevice>();
            var byContainer = new Dictionary<Guid, BtAudioDevice>();
            var byAddress = new Dictionary<ulong, BtAudioDevice>();

            string[] ids = CfgMgr.DeviceIds("BTHENUM");
            foreach (string id in ids)
            {
                Match m = BtDeviceRx.Match(id);
                if (!m.Success) continue;
                var dev = new BtAudioDevice();
                dev.Address = ulong.Parse(m.Groups[1].Value, NumberStyles.HexNumber);
                dev.Name = CfgMgr.StringProperty(id, PKEY_Device_FriendlyName);
                dev.Container = CfgMgr.GuidProperty(id, PKEY_Device_ContainerId);
                devices.Add(dev);
                byAddress[dev.Address] = dev;
                if (dev.Container.HasValue) byContainer[dev.Container.Value] = dev;
            }
            foreach (string id in ids)
            {
                Match m = BtServiceRx.Match(id);
                BtAudioDevice dev;
                if (!m.Success || !byAddress.TryGetValue(ulong.Parse(m.Groups[3].Value, NumberStyles.HexNumber), out dev))
                    continue;
                dev.Vid = int.Parse(m.Groups[1].Value, NumberStyles.HexNumber) & 0xFFFF;
                dev.Pid = int.Parse(m.Groups[2].Value, NumberStyles.HexNumber);
            }

            foreach (var ep in AllEndpoints(DEVICE_STATEMASK_ALL))
            {
                if (ep.FilterId == null) continue;
                BtAudioDevice dev = null;
                if (ep.Container.HasValue) byContainer.TryGetValue(ep.Container.Value, out dev);
                if (dev == null && ep.FilterAddress != 0) byAddress.TryGetValue(ep.FilterAddress, out dev);
                if (dev == null) continue;

                KsFilter filter = dev.Filters.FirstOrDefault(f => string.Equals(f.Id, ep.FilterId, StringComparison.OrdinalIgnoreCase));
                if (filter == null)
                {
                    filter = new KsFilter();
                    filter.Id = ep.FilterId;
                    filter.Kind = ep.Kind;
                    dev.Filters.Add(filter);
                }
                filter.Endpoints.Add(ep);
            }

            devices.RemoveAll(d => d.Filters.Count == 0);
            foreach (var dev in devices)
            {
                if (dev.Name == null) dev.Name = dev.Filters.SelectMany(f => f.Endpoints).Select(e => e.InterfaceName).FirstOrDefault(n => n != null);
                dev.Filters.Sort((a, b) => a.Kind.CompareTo(b.Kind));
            }
            return devices;
        }

        // Re-reads the device, since offload stacks can create new endpoints and
        // filters on every connection.
        public BtAudioDevice Refresh(BtAudioDevice dev)
        {
            foreach (var d in Discover())
                if (d.Address == dev.Address) return d;
            return dev;
        }

        List<EndpointInfo> AllEndpoints(uint stateMask)
        {
            IMMDeviceCollection collection;
            enumerator.EnumAudioEndpoints(E_DATAFLOW_ALL, stateMask, out collection);
            uint count;
            collection.GetCount(out count);
            var list = new List<EndpointInfo>((int)count);
            for (uint i = 0; i < count; i++)
            {
                IMMDevice ep;
                collection.Item(i, out ep);
                string id;
                ep.GetId(out id);
                EndpointInfo info;
                if (!endpointCache.TryGetValue(id, out info))
                {
                    info = ReadEndpoint(ep, id);
                    endpointCache[id] = info;
                }
                list.Add(info);
            }
            return list;
        }

        static EndpointInfo ReadEndpoint(IMMDevice ep, string id)
        {
            var info = new EndpointInfo();
            info.Id = id;
            IPropertyStore store;
            ep.OpenPropertyStore(STGM_READ, out store);
            info.Name = GetString(store, PKEY_Device_FriendlyName);
            info.InterfaceName = GetString(store, PKEY_DeviceInterface_FriendlyName);
            info.Container = GetGuid(store, PKEY_Device_ContainerId);
            var endpoint = ep as IMMEndpoint;
            if (endpoint != null) endpoint.GetDataFlow(out info.Flow);
            info.FilterId = TryGetFilterId(ep);

            string lower = (info.FilterId ?? "").ToLowerInvariant();
            Match m = FilterAddressRx.Match(lower);
            if (m.Success) info.FilterAddress = ulong.Parse(m.Groups[1].Value, NumberStyles.HexNumber);

            // bthenum A2DP ({0000110b} = AudioSink) is always stereo, bthhfenum always
            // hands-free. Offload stacks give no such hint: there the microphone and
            // endpoints named "... Hands-Free" are hands-free, everything else stereo.
            if (lower.Contains("{0000110b-")) info.Kind = ProfileKind.Stereo;
            else if (lower.Contains("bthhfenum") || info.Flow == 1) info.Kind = ProfileKind.HandsFree;
            else if ((info.InterfaceName ?? "").IndexOf("Hands-Free", StringComparison.OrdinalIgnoreCase) >= 0) info.Kind = ProfileKind.HandsFree;
            else info.Kind = ProfileKind.Stereo;
            return info;
        }

        // Diagnostic: every audio endpoint with the KS filter it hangs off.
        public void Dump()
        {
            foreach (var ep in AllEndpoints(DEVICE_STATEMASK_ALL))
            {
                Console.WriteLine(string.Format("[{0}] {1}", StateName(EndpointState(ep.Id)), ep.Name));
                Console.WriteLine("    endpoint  " + ep.Id);
                Console.WriteLine("    interface " + ep.InterfaceName);
                Console.WriteLine("    container " + (ep.Container.HasValue ? ep.Container.Value.ToString() : "none"));
                Console.WriteLine("    filter    " + (ep.FilterId ?? "(none)"));
            }
        }

        static string TryGetFilterId(IMMDevice ep)
        {
            try
            {
                object obj;
                Guid iid = IID_IDeviceTopology;
                ep.Activate(ref iid, CLSCTX_ALL, IntPtr.Zero, out obj);
                var topology = (IDeviceTopology)obj;
                uint connectors;
                topology.GetConnectorCount(out connectors);
                for (uint c = 0; c < connectors; c++)
                {
                    try
                    {
                        IConnector connector;
                        topology.GetConnector(c, out connector);
                        string id;
                        connector.GetDeviceIdConnectedTo(out id);
                        if (!string.IsNullOrEmpty(id)) return id;
                    }
                    catch (Exception) { }
                }
            }
            catch (Exception) { }
            return null;
        }

        static string GetString(IPropertyStore store, PropertyKey key)
        {
            PropVariant pv;
            try { store.GetValue(ref key, out pv); }
            catch (Exception) { return null; }
            try
            {
                return pv.VarType == 31 /* VT_LPWSTR */ ? Marshal.PtrToStringUni(pv.Pointer) : null;
            }
            finally { NativeMethods.PropVariantClear(ref pv); }
        }

        static Guid? GetGuid(IPropertyStore store, PropertyKey key)
        {
            PropVariant pv;
            try { store.GetValue(ref key, out pv); }
            catch (Exception) { return null; }
            try
            {
                if (pv.VarType == 72 /* VT_CLSID */ && pv.Pointer != IntPtr.Zero)
                    return (Guid)Marshal.PtrToStructure(pv.Pointer, typeof(Guid));
                return null;
            }
            finally { NativeMethods.PropVariantClear(ref pv); }
        }

        // ---- state ----

        public uint EndpointState(string endpointId)
        {
            try
            {
                IMMDevice d;
                enumerator.GetDevice(endpointId, out d);
                uint state;
                d.GetState(out state);
                return state;
            }
            catch (Exception) { return 0; }
        }

        static bool Belongs(EndpointInfo ep, BtAudioDevice dev)
        {
            if (dev.Container.HasValue && ep.Container.HasValue) return ep.Container.Value == dev.Container.Value;
            return ep.FilterAddress != 0 && ep.FilterAddress == dev.Address;
        }

        // Enumerates only active endpoints, so endpoints created after discovery
        // (as offload stacks do) are still seen.
        public Snapshot Take(BtAudioDevice dev)
        {
            var s = new Snapshot();
            s.Acl = radio.IsConnected(dev.Address);
            if (dev.Has(ProfileKind.Stereo)) s.Stereo = false;
            if (dev.Has(ProfileKind.HandsFree)) s.HandsFree = false;
            foreach (var ep in AllEndpoints(DEVICE_STATE_ACTIVE))
            {
                if (!Belongs(ep, dev)) continue;
                if (ep.Kind == ProfileKind.Stereo) s.Stereo = true;
                else s.HandsFree = true;
            }
            return s;
        }

        // Filters that still have a present endpoint; stale ones (left behind by
        // driver changes or earlier offload sessions) are skipped unless nothing else exists.
        List<KsFilter> LiveFilters(BtAudioDevice dev, bool allFilters)
        {
            if (allFilters) return dev.Filters.ToList();
            var live = dev.Filters.Where(f => f.Endpoints.Any(e => EndpointState(e.Id) != DEVICE_STATE_NOTPRESENT)).ToList();
            return live.Count > 0 ? live : dev.Filters.ToList();
        }

        // ---- kernel streaming one-shot commands ----

        IKsControl OpenKs(KsFilter filter, out string error)
        {
            error = null;
            try
            {
                IMMDevice dev;
                enumerator.GetDevice(filter.Id, out dev);
                object obj;
                Guid iid = IID_IKsControl;
                dev.Activate(ref iid, CLSCTX_ALL, IntPtr.Zero, out obj);
                return (IKsControl)obj;
            }
            catch (InvalidCastException)
            {
                error = "filter does not expose IKsControl";
            }
            catch (Exception ex)
            {
                // COM interop maps some HRESULTs to other exception types
                // (0x80070003 becomes DirectoryNotFoundException), so catch them all.
                error = string.Format("cannot open filter (0x{0:X8})", Marshal.GetHRForException(ex));
            }
            return null;
        }

        static int SendOneShot(IKsControl ks, uint propertyId)
        {
            var p = new KsIdentifier();
            p.Set = KSPROPSETID_BtAudio;
            p.Id = propertyId;
            p.Flags = KSPROPERTY_TYPE_GET;
            uint returned;
            return ks.KsProperty(ref p, (uint)Marshal.SizeOf(typeof(KsIdentifier)), IntPtr.Zero, 0, out returned);
        }

        // Returns the profile kinds whose filter accepted the command.
        HashSet<ProfileKind> IssueAll(IEnumerable<KsFilter> filters, uint propertyId, Stopwatch sw)
        {
            var accepted = new HashSet<ProfileKind>();
            string verb = propertyId == KSPROPERTY_ONESHOT_RECONNECT ? "reconnect" : "disconnect";
            foreach (var f in filters)
            {
                string label = string.Format("{0} {1} via {2}", verb, KindName(f.Kind), FilterOrigin(f.Id));
                string error;
                IKsControl ks = OpenKs(f, out error);
                if (ks == null)
                {
                    Log(sw.ElapsedMilliseconds, label + ": " + error);
                    continue;
                }
                long before = sw.ElapsedMilliseconds;
                int hr = SendOneShot(ks, propertyId);
                long after = sw.ElapsedMilliseconds;
                Log(after, string.Format("{0} -> 0x{1:X8}{2} (call took {3} ms)", label, hr, hr == 0 ? " OK" : "", after - before));
                if (hr == 0) accepted.Add(f.Kind);
            }
            return accepted;
        }

        // ---- operations ----

        public ConnectResult Connect(BtAudioDevice dev, bool stereoOnly, bool allFilters, int timeoutMs)
        {
            var result = new ConnectResult();
            dev = Refresh(dev);
            var filters = LiveFilters(dev, allFilters).Where(f => !stereoOnly || f.Kind == ProfileKind.Stereo).ToList();
            if (filters.Count == 0)
            {
                Console.WriteLine("  no matching driver filter for this device");
                return result;
            }

            var sw = Stopwatch.StartNew();
            Snapshot prev = Take(dev);
            Log(0, "start: " + Describe(prev));
            if (prev.AudioReady)
            {
                // Timing a connection that already exists would measure nothing.
                Log(0, "audio is already active, nothing to time");
                return result;
            }
            var accepted = IssueAll(filters, KSPROPERTY_ONESHOT_RECONNECT, sw);

            // Only wait for hands-free when its driver took the command; a disabled or
            // stale hands-free filter would otherwise hold every run until the timeout.
            bool wantHandsFree = !stereoOnly && accepted.Contains(ProfileKind.HandsFree);
            while (sw.ElapsedMilliseconds < timeoutMs)
            {
                Snapshot cur = Take(dev);
                long ms = sw.ElapsedMilliseconds;
                LogChanges(prev, cur, ms);
                if (result.ReadyMs < 0 && cur.AudioReady)
                {
                    result.ReadyMs = ms;
                    Log(ms, ">>> audio ready");
                }
                prev = cur;
                if (result.ReadyMs >= 0 && (!wantHandsFree || cur.HandsFree == true)) break;
                Thread.Sleep(PollIntervalMs);
            }
            if (result.ReadyMs < 0)
                Log(sw.ElapsedMilliseconds, string.Format("timed out after {0} s, audio not ready", timeoutMs / 1000));
            else if (wantHandsFree && prev.HandsFree != true)
                Log(sw.ElapsedMilliseconds, "hands-free did not come up before the timeout");
            return result;
        }

        public long Disconnect(BtAudioDevice dev, bool allFilters, bool acl, int timeoutMs)
        {
            dev = Refresh(dev);
            var sw = Stopwatch.StartNew();
            Snapshot prev = Take(dev);
            Log(0, "start: " + Describe(prev));
            if (acl)
            {
                int err = radio.DisconnectAcl(dev.Address);
                Log(sw.ElapsedMilliseconds, err == 0 ? "ACL disconnect OK" : string.Format("ACL disconnect failed (win32 error {0})", err));
            }
            else
            {
                // Hands-free first, so the headset does not briefly fall back to it.
                IssueAll(LiveFilters(dev, allFilters).OrderByDescending(f => f.Kind == ProfileKind.HandsFree), KSPROPERTY_ONESHOT_DISCONNECT, sw);
            }

            long goneMs = -1;
            while (sw.ElapsedMilliseconds < timeoutMs)
            {
                Snapshot cur = Take(dev);
                long ms = sw.ElapsedMilliseconds;
                LogChanges(prev, cur, ms);
                prev = cur;
                if (goneMs < 0 && !cur.AnyAudio) goneMs = ms;
                // The ACL link may linger after the profiles close; wait for it briefly.
                if (goneMs >= 0 && (cur.Acl != true || ms - goneMs > 3000)) break;
                Thread.Sleep(PollIntervalMs);
            }
            if (goneMs < 0)
                Log(sw.ElapsedMilliseconds, string.Format("timed out after {0} s, audio still active", timeoutMs / 1000));
            return goneMs;
        }

        public void Watch(BtAudioDevice dev)
        {
            bool keys = !Console.IsInputRedirected;
            Console.WriteLine(keys
                ? "Press Enter to mark t0 (right when you click Connect in Settings). Q or Esc quits."
                : "Input is redirected: no t0 marking. Ctrl+C quits.");
            var sw = Stopwatch.StartNew();
            long mark = 0;
            Snapshot prev = Take(dev);
            Log(0, "start: " + Describe(prev));
            while (true)
            {
                if (keys && Console.KeyAvailable)
                {
                    var k = Console.ReadKey(true).Key;
                    if (k == ConsoleKey.Q || k == ConsoleKey.Escape) break;
                    if (k == ConsoleKey.Enter)
                    {
                        mark = sw.ElapsedMilliseconds;
                        Console.WriteLine("---- t0 marked, times below are relative to it ----");
                    }
                }
                Snapshot cur = Take(dev);
                long ms = sw.ElapsedMilliseconds - mark;
                LogChanges(prev, cur, ms);
                if (!prev.AudioReady && cur.AudioReady) Log(ms, ">>> audio ready");
                prev = cur;
                Thread.Sleep(PollIntervalMs);
            }
        }

        // ---- output helpers ----

        static void Log(long ms, string text)
        {
            Console.WriteLine(string.Format("  +{0,6} ms  {1}", ms, text));
        }

        static void LogChanges(Snapshot a, Snapshot b, long ms)
        {
            if (a.Acl != b.Acl && b.Acl.HasValue) Log(ms, "ACL link " + (b.Acl.Value ? "up" : "down"));
            if (a.Stereo != b.Stereo && b.Stereo.HasValue) Log(ms, "stereo " + (b.Stereo.Value ? "active" : "inactive"));
            if (a.HandsFree != b.HandsFree && b.HandsFree.HasValue) Log(ms, "hands-free " + (b.HandsFree.Value ? "active" : "inactive"));
        }

        public static string Describe(Snapshot s)
        {
            var parts = new List<string>();
            parts.Add("ACL " + (s.Acl.HasValue ? (s.Acl.Value ? "up" : "down") : "unknown"));
            if (s.Stereo.HasValue) parts.Add("stereo " + (s.Stereo.Value ? "active" : "inactive"));
            if (s.HandsFree.HasValue) parts.Add("hands-free " + (s.HandsFree.Value ? "active" : "inactive"));
            return string.Join(", ", parts.ToArray());
        }

        public static string KindName(ProfileKind k)
        {
            return k == ProfileKind.Stereo ? "stereo" : "hands-free";
        }

        // "bthenum", "bthhfenum", "intelaudio", ...: the bus enumerator of the filter.
        public static string FilterOrigin(string filterId)
        {
            int start = filterId.IndexOf(@"\\?\", StringComparison.Ordinal);
            if (start < 0) return "?";
            start += 4;
            int end = filterId.IndexOf('#', start);
            return (end > start ? filterId.Substring(start, end - start) : filterId.Substring(start)).ToLowerInvariant();
        }

        public static string StateName(uint s)
        {
            switch (s)
            {
                case 1: return "active";
                case 2: return "disabled";
                case 4: return "not present";
                case 8: return "unplugged";
                default: return "unknown(" + s + ")";
            }
        }

        public static string FormatAddress(ulong a)
        {
            if (a == 0) return "unknown";
            string h = a.ToString("X12");
            return string.Join(":", Enumerable.Range(0, 6).Select(i => h.Substring(i * 2, 2)).ToArray());
        }

        // Classic Bluetooth product IDs that are well established or confirmed on
        // real hardware. Anything else is printed as a raw ID.
        public static string ModelName(int pid)
        {
            switch (pid)
            {
                case 0x2002: return "AirPods (1st gen)";
                case 0x200F: return "AirPods (2nd gen)";
                case 0x2013: return "AirPods (3rd gen)";
                case 0x200E: return "AirPods Pro";
                case 0x2014: return "AirPods Pro 2";
                case 0x2024: return "AirPods Pro 2 (USB-C)";
                case 0x2027: return "AirPods Pro 3";
                case 0x200A: return "AirPods Max";
                default: return null;
            }
        }
    }

    // ---------------------------------------------------------------------
    // Command line
    // ---------------------------------------------------------------------

    static class Program
    {
        const string Usage =
@"QuickPods probe - measures direct Bluetooth audio (re)connect speed

usage:
  quickpods-probe list [-v]
  quickpods-probe connect    [target] [--stereo-only] [--all-filters] [--timeout <s>]
  quickpods-probe disconnect [target] [--all-filters] [--acl] [--timeout <s>]
  quickpods-probe bench      [target] [-n <rounds>] [--gap <s>] [--stereo-only] [--all-filters] [--acl]
  quickpods-probe watch      [target]
  quickpods-probe dump

target: the number shown by 'list', or part of the device name.
        May be omitted when exactly one Apple device is paired.

  connect     trigger the connection through the audio driver and time it
  disconnect  drop the connection the same way
  bench       repeat disconnect + connect and print min/median/max
  watch       only observe; press Enter when you click Connect in Settings
              to time the Settings app for comparison
  dump        every audio endpoint and its driver filter (for bug reports)

  --all-filters  also send the command to filters whose endpoints look stale
  --acl          disconnect by dropping the Bluetooth link instead of via the audio driver";

        [MTAThread]
        static int Main(string[] args)
        {
            try { return Run(args); }
            catch (Exception ex)
            {
                Console.Error.WriteLine("error: " + ex.Message);
                return 1;
            }
        }

        static int Run(string[] args)
        {
            string command = null, target = null;
            bool verbose = false, stereoOnly = false, allFilters = false, acl = false;
            int timeoutS = 15, rounds = 5, gapS = 3;

            for (int i = 0; i < args.Length; i++)
            {
                string a = args[i];
                switch (a)
                {
                    case "-v": case "--verbose": verbose = true; break;
                    case "--stereo-only": case "--a2dp-only": stereoOnly = true; break;
                    case "--all-filters": allFilters = true; break;
                    case "--acl": acl = true; break;
                    case "--timeout": timeoutS = IntArg(args, ref i); break;
                    case "-n": rounds = IntArg(args, ref i); break;
                    case "--gap": gapS = IntArg(args, ref i); break;
                    case "-h": case "--help": case "/?": Console.WriteLine(Usage); return 0;
                    default:
                        if (a.StartsWith("-")) throw new ArgumentException("unknown option " + a);
                        if (command == null) command = a.ToLowerInvariant();
                        else if (target == null) target = a;
                        else throw new ArgumentException("unexpected argument " + a);
                        break;
                }
            }
            if (command == null)
            {
                Console.WriteLine(Usage);
                return 0;
            }

            using (var probe = new Probe())
            {
                if (command == "dump")
                {
                    probe.Dump();
                    return 0;
                }
                if (!probe.RadioAvailable)
                    Console.WriteLine("note: no Bluetooth radio found through bthprops; ACL state will show as unknown");

                List<BtAudioDevice> devices = probe.Discover();
                if (command == "list")
                {
                    List(probe, devices, verbose);
                    return 0;
                }

                BtAudioDevice dev = Resolve(devices, target);
                if (dev == null) return 2;
                Console.WriteLine(string.Format("device: {0}", Title(dev)));

                switch (command)
                {
                    case "connect":
                    {
                        if (probe.Take(dev).AudioReady)
                        {
                            Console.WriteLine("already connected; run 'disconnect' first to time a fresh connection");
                            return 0;
                        }
                        Console.WriteLine(stereoOnly ? "connecting (stereo only)..." : "connecting (all profiles)...");
                        ConnectResult r = probe.Connect(dev, stereoOnly, allFilters, timeoutS * 1000);
                        Console.WriteLine(r.ReadyMs >= 0
                            ? string.Format("result: audio ready in {0} ms", r.ReadyMs)
                            : "result: failed");
                        return r.ReadyMs >= 0 ? 0 : 3;
                    }
                    case "disconnect":
                    {
                        Console.WriteLine("disconnecting...");
                        long ms = probe.Disconnect(dev, allFilters, acl, timeoutS * 1000);
                        Console.WriteLine(ms >= 0 ? string.Format("result: audio gone in {0} ms", ms) : "result: failed");
                        return ms >= 0 ? 0 : 3;
                    }
                    case "bench":
                        return Bench(probe, dev, rounds, gapS, stereoOnly, allFilters, acl, timeoutS);
                    case "watch":
                        probe.Watch(dev);
                        return 0;
                    default:
                        throw new ArgumentException("unknown command " + command);
                }
            }
        }

        static int Bench(Probe probe, BtAudioDevice dev, int rounds, int gapS, bool stereoOnly, bool allFilters, bool acl, int timeoutS)
        {
            var times = new List<long>();
            int failures = 0;
            for (int i = 1; i <= rounds; i++)
            {
                Console.WriteLine(string.Format("-- round {0}/{1} --", i, rounds));
                if (probe.Take(dev).AnyAudio)
                {
                    Console.WriteLine("disconnecting...");
                    if (probe.Disconnect(dev, allFilters, acl, 10000) < 0)
                    {
                        Console.WriteLine("disconnect failed, so a connection cannot be timed; stopping");
                        failures++;
                        break;
                    }
                }
                Console.WriteLine(string.Format("waiting {0} s before connecting...", gapS));
                Thread.Sleep(gapS * 1000);
                Console.WriteLine("connecting...");
                ConnectResult r = probe.Connect(dev, stereoOnly, allFilters, timeoutS * 1000);
                if (r.ReadyMs >= 0) times.Add(r.ReadyMs);
                else failures++;
            }

            Console.WriteLine();
            Console.WriteLine(string.Format("summary ({0}, {1} rounds):", stereoOnly ? "stereo only" : "all profiles", rounds));
            if (times.Count > 0)
            {
                times.Sort();
                long median = times.Count % 2 == 1
                    ? times[times.Count / 2]
                    : (times[times.Count / 2 - 1] + times[times.Count / 2]) / 2;
                Console.WriteLine(string.Format("  audio ready: min {0} ms, median {1} ms, max {2} ms",
                    times[0], median, times[times.Count - 1]));
                Console.WriteLine("  all: " + string.Join(", ", times.Select(t => t + " ms").ToArray()));
            }
            Console.WriteLine(string.Format("  failures: {0}", failures));
            return failures == 0 ? 0 : 3;
        }

        static void List(Probe probe, List<BtAudioDevice> devices, bool verbose)
        {
            if (devices.Count == 0)
            {
                Console.WriteLine("no Bluetooth audio devices found (is the headset paired?)");
                return;
            }
            Console.WriteLine("Bluetooth audio devices (* = Apple):");
            for (int i = 0; i < devices.Count; i++)
            {
                BtAudioDevice d = devices[i];
                Console.WriteLine(string.Format(" [{0}]{1} {2}", i + 1, d.IsApple ? "*" : " ", Title(d)));
                Console.WriteLine(string.Format("       address {0}   now: {1}",
                    Probe.FormatAddress(d.Address), Probe.Describe(probe.Take(d))));
                if (!verbose) continue;
                Console.WriteLine(string.Format("       container {0}", d.Container.HasValue ? d.Container.Value.ToString() : "none"));
                foreach (var f in d.Filters)
                {
                    Console.WriteLine(string.Format("       {0} filter via {1}: {2}", Probe.KindName(f.Kind), Probe.FilterOrigin(f.Id), f.Id));
                    foreach (var e in f.Endpoints)
                        Console.WriteLine(string.Format("         {0} endpoint [{1}] {2}  ({3})",
                            e.Flow == 0 ? "render " : "capture", Probe.StateName(probe.EndpointState(e.Id)), e.Name, e.Id));
                }
            }
        }

        static string Title(BtAudioDevice d)
        {
            string model = "";
            if (d.Pid >= 0)
            {
                string known = d.Vid == 0x004C ? Probe.ModelName(d.Pid) : null;
                model = string.Format("  [{0}VID 0x{1:X4} PID 0x{2:X4}]", known != null ? known + ", " : "", d.Vid, d.Pid);
            }
            string origins = string.Join(", ", d.Filters.Select(f => Probe.FilterOrigin(f.Id)).Distinct().ToArray());
            return string.Format("{0}{1}  (drivers: {2})", d.Name ?? "(unnamed)", model, origins);
        }

        static BtAudioDevice Resolve(List<BtAudioDevice> devices, string target)
        {
            if (target == null)
            {
                var apple = devices.Where(d => d.IsApple).ToList();
                if (apple.Count == 1) return apple[0];
                if (devices.Count == 1) return devices[0];
                Console.Error.WriteLine(devices.Count == 0
                    ? "no Bluetooth audio devices found"
                    : "several devices found; pass the number from 'list' or part of the name");
                return null;
            }
            int index;
            if (int.TryParse(target, out index) && index >= 1 && index <= devices.Count)
                return devices[index - 1];
            var matches = devices.Where(d => d.Name != null &&
                d.Name.IndexOf(target, StringComparison.OrdinalIgnoreCase) >= 0).ToList();
            if (matches.Count == 1) return matches[0];
            Console.Error.WriteLine(matches.Count == 0
                ? "no device matches '" + target + "'"
                : "'" + target + "' matches several devices; be more specific");
            return null;
        }

        static int IntArg(string[] args, ref int i)
        {
            int value;
            if (i + 1 >= args.Length || !int.TryParse(args[i + 1], out value) || value <= 0)
                throw new ArgumentException(args[i] + " needs a positive number");
            i++;
            return value;
        }
    }
}
