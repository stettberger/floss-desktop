# Floss D-Bus API reference (for the org.bluez shim)

Source: `/home/stettberger/p/floss/upstream/bt` (tag android-17.0.0_r2).
All paths below are relative to `floss/rust/linux/` in that tree unless they
start with `system/` or `floss/rust/topshim`. Line numbers refer to that tag.
Note: the tree layout differs from the task hint: the Bluetooth stack lives in
`floss/rust/linux/stack`, the enums in `floss/rust/topshim/src/btif.rs`.

Legend: **[V]** = verified in source, **[U]** = could not verify / inference.

---------------------------------------------------------------------------
## 1. Bus names and object paths

Floss runs two daemons, both on the **system bus** (`new_system_sync`):

| Daemon | Binary | Bus name(s) | Source |
|---|---|---|---|
| Manager | `btmanagerd` (crate `manager_service`) | `org.chromium.bluetooth.Manager` | `mgmt/src/main.rs:154` |
| Adapter | `btadapterd` (crate `btadapterd`), one process per adapter | `org.chromium.bluetooth` | `service/src/main.rs:40,89` |

* All adapter daemons request the SAME well-known name `org.chromium.bluetooth`
  with `request_name(name, false, true, false)` (allow_replacement=false,
  replace_existing=true, do_not_queue=false) [V]. In practice one daemon per
  adapter is started, so with several adapters the name is contended; the
  distinction between adapters is made only by object path [U: multi-adapter
  behaviour not tested].
* Manager object: `/org/chromium/bluetooth/Manager` exports
  `org.chromium.bluetooth.Manager` and `org.chromium.bluetooth.Experimental`
  (`mgmt/src/main.rs:130-152`). Also the manager exports an ObjectManager at `/`.
* Adapter objects use `/org/chromium/bluetooth/hci{N}/{name}`
  (`service/src/interface_manager.rs:30-33`, client mirror
  `client/src/dbus_iface.rs:83-85`). `N` is the **virtual HCI index**
  (`--index`/`INDEX=` arg of btadapterd, `service/src/main.rs:96`), NOT
  necessarily the kernel `hciN` (real index is passed separately as
  `HCI=`; state machine maps virtual<->real:
  `mgmt/src/state_machine.rs:978-1072,1198-1260`). All Manager API calls
  (`Start(i32)`, `GetAvailableAdapters`) use the virtual index.

Objects exported per adapter (`service/src/interface_manager.rs:143-230`),
inserted lazily when the corresponding stack API becomes ready (`APIMessage::IsReady`):

| Path suffix | Interfaces on it | Ready event |
|---|---|---|
| `hciN/adapter` | `org.chromium.bluetooth.Bluetooth`, `.BluetoothQALegacy`, `.SocketManager`, `.Suspend` | Adapter |
| `hciN/logging` | `.Logging` | Adapter |
| `hciN/qa` | `.BluetoothQA` | Adapter |
| `hciN/admin` | `.BluetoothAdmin` | Admin |
| `hciN/gatt` | `.BluetoothGatt` | Gatt |
| `hciN/media` | `.BluetoothMedia` | Media |
| `hciN/telephony` | `.BluetoothTelephony` | Media |
| `hciN/battery_provider_manager` | `.BatteryProviderManager` | Battery |
| `hciN/battery_manager` | `.BatteryManager` | Battery |

Note: **socket_manager is NOT its own path**; it is an extra interface on
`hciN/adapter`. Likewise Suspend. [V]

Readiness signalling: adapter daemon exports `org.freedesktop.DBus.ObjectManager`
at `/` (`interface_manager.rs:80-84`), so objects appear as `InterfacesAdded`
signals. btmanagerd itself waits for `InterfacesAdded` for the adapter interface
from the `org.chromium.bluetooth` owner (`mgmt/src/service_watcher.rs:122-190`).
The shim should likewise wait for `.../hciN/adapter` (and later gatt/media/...)
rather than assuming they exist right after `Manager.Start`.

Lifecycle: `btmanagerd` launches `btadapterd` via direct spawn, upstart
(`start btadapterd INDEX=n HCI=m`) or systemd template
`btadapterd@{virt}_{real}.service` (`state_machine.rs:978,1015,1054`). The stack
is auto-initialised/enabled on daemon start; `Bluetooth.Init/Enable/Disable/Cleanup`
are NOT exposed on D-Bus (`iface_bluetooth.rs:487-505`).

Client-side callback objects (conventions of `btclient`, `client/src/main.rs:454,599-620`):
`/org/chromium/bluetooth/client/bluetooth_manager_callback`,
`/org/chromium/bluetooth/client/{N}/bluetooth_callback`, `.../bluetooth_conn_callback`,
`.../suspend_callback`, `.../scanner_callback`, `.../advertising_set_callback`,
`.../admin_callback`, `.../socket_manager_callback`, `.../qa_manager_callback`,
`.../bluetooth_media_callback`, `.../bluetooth_telephony_callback`,
`.../battery_manager_callback`. Paths are free-form; Floss simply uses whatever
path the client passes (see section 2.0).

---------------------------------------------------------------------------
## 2. Interfaces

### 2.0 Common conventions: callback registration pattern  [V]

Every `Box<dyn ICallback + Send>` argument is marshalled as a D-Bus
**object path** (`o`) (`dbus_projection/dbus_macros/src/lib.rs:996-1024`).
Pattern:

1. Client exports an object at some path of its own on its own connection
   implementing the callback interface (e.g. `org.chromium.bluetooth.BluetoothCallback`).
2. Client calls `RegisterCallback(o path)` on the server object. Server records
   `(sender unique bus name, path)` (`remote__` = message sender,
   macro lib.rs:~214 `ctx.message().sender()`), so callbacks are
   addressed to the caller's **unique name** (`:1.42`), not a well-known name.
3. Server returns a `u32` callback id (for most interfaces) used with
   `UnregisterCallback(u32)`.
4. Server watches `NameOwnerChanged` (`dbus_projection/src/lib.rs:105-150`);
   when the client's unique name vanishes the callback is dropped automatically.
5. Server invokes callbacks as ordinary **method calls** (not signals) with a
   2 s timeout (macro lib.rs:~862-875), `interface = callback iface name`, method =
   PascalCase name. Replies are awaited in order per callback object
   (`cb_futures` queue), results ignored. So the shim's callback objects MUST
   exist before registering and should reply (empty reply) to every call;
   unimplemented methods just produce an ignored error.

Registration return types are inconsistent: Manager.RegisterCallback returns
nothing; Bluetooth.RegisterCallback/RegisterConnectionCallback return `u32`;
Suspend.RegisterCallback returns `bool`; BluetoothMedia.RegisterCallback and
Telephony.RegisterTelephonyCallback return `bool` (no unregister);
SocketManager.RegisterCallback returns `CallbackId` (u32).

Method call errors: bad arguments => `org.freedesktop.DBus.Error.InvalidArgs`
(`MethodErr::invalid_arg`, macro lib.rs:218). Failure is otherwise reported in
return values (bool/BtStatus), not D-Bus errors. A Rust `panic` in a handler
(e.g. `SetPasskey` with len != 4, see 2.2) would kill btadapterd [V: code
uses `copy_from_slice`].

Type mapping (macro lib.rs ~1250-1330, `service/src/dbus_arg.rs`):
`bool b`, `u8 y`, `i8 -> i16 n` (D-Bus has no signed byte), `u16 q`, `i32 i`,
`u32 u`, `u64 t`, `i64 x`, `f64 d`, `String s`, `Vec<T> a`, `HashMap a{..}`,
`File` = unix fd `h`, enums = `u32` (via `impl_dbus_arg_enum!`,
`dbus_projection/src/lib.rs:264-290`) [V], structs = `a{sv}` (see 3),
`Option<T>` = `a{sv}` with optional key `"optional_value"` (empty dict = None)
(macro lib.rs:1046,1340-1385), `Uuid` = `ay` (16 bytes; 2/4/16-byte inputs
accepted, `topshim/src/btif.rs:575-590`; `iface_bluetooth.rs:43-59`),
`RawAddress` = `s` "AA:BB:CC:DD:EE:FF" (see 3).

### 2.1 Manager - `org.chromium.bluetooth.Manager`

Bus `org.chromium.bluetooth.Manager`, path `/org/chromium/bluetooth/Manager`.
Definition: `mgmt/src/bluetooth_manager_dbus.rs:27-97`, trait
`mgmt/src/iface_bluetooth_manager.rs:21-65`, impl `mgmt/src/bluetooth_manager.rs:93-230`.

| Method | In | Out | Notes |
|---|---|---|---|
| `Start` | `i32 hci` | - | persists enabled flag in config, starts btadapterd; no-op if enabled or absent. Returns immediately, completion via callback |
| `Stop` | `i32 hci` | - | |
| `GetAdapterEnabled` | `i32` | `b` | |
| `RegisterCallback` | `o` | - | ManagerCallback, see below |
| `GetFlossEnabled` / `SetFlossEnabled` | - / `b` | `b` / - | Enabling stops BlueZ via `initctl stop bluetoothd` (ChromeOS upstart) and migrates device keys (`bluetooth_manager.rs:~150-180`, `migrate.rs`); **ChromeOS specific, will fail/no-op on a plain Linux box** [U] |
| `GetAvailableAdapters` | - | `aa{sv}` | each dict `{hci_interface: i32, enabled: b}` (`AdapterWithEnabled`, dbus.rs:16-20) |
| `GetDefaultAdapter` | - | `i` | |
| `SetDesiredDefaultAdapter` | `i32` | - | |
| `GetFlossApiVersion` | - | `u` | `(major<<16)|minor` of crate `manager_service` version 0.7.1, i.e. 0x00000007 (`mgmt/Cargo.toml:3`, `bluetooth_manager.rs:208-212`) |
| `SetTabletMode` | `b` | - | |
| `GetUnstableAflagsUseMode` / `SetUnstableAflagsUseMode` | - / `u` | `u` / `b` | enum Auto=0, ForceUse=1, ForceNoUse=2 (`config_util.rs:265-270`) |

Experimental interface `org.chromium.bluetooth.Experimental` on the same path:
`mgmt/src/bluetooth_experimental_dbus.rs` (24 lines) [V exists; methods not enumerated].

Callback `org.chromium.bluetooth.ManagerCallback` (`bluetooth_manager_dbus.rs:105-115`):

| Method | Args |
|---|---|
| `OnHciDeviceChanged` | `i32 hci, b present` |
| `OnHciEnabledChanged` | `i32 hci, b enabled` |
| `OnDefaultAdapterChanged` | `i32 hci` |

Equivalent BlueZ flow: adapter appears => `OnHciDeviceChanged(n,true)`; after
`Start(n)` => `OnHciEnabledChanged(n,true)` fires once btadapterd is up; only
then are `hciN/adapter` etc. exported. `OnDefaultAdapterChanged` is NOT sent
at start-up (iface doc comment `iface_bluetooth_manager.rs:50-56`).

Persistence: `Start/Stop` write `hciN` enabled flag in a config file
(`config_util::modify_hci_n_enabled`), so the shim calling `Start` has a
persistent side effect [V].

### 2.2 Adapter - `org.chromium.bluetooth.Bluetooth`

Path `/org/chromium/bluetooth/hci{N}/adapter`. Server: `service/src/iface_bluetooth.rs:457-~790`;
trait `stack/src/bluetooth.rs:78-250`.

Callbacks and registration (all PascalCase, interface names verbatim):

* `RegisterCallback(o) -> u32`, `UnregisterCallback(u32) -> b`
* `RegisterConnectionCallback(o) -> u32`, `UnregisterConnectionCallback(u32) -> b`

Adapter state / properties:

| Method | In | Out |
|---|---|---|
| `GetAddress` | - | `s` (adapter BD_ADDR) |
| `GetUuids` | - | `aay` |
| `GetName` / `SetName` | - / `s` | `s` / `b` |
| `GetBluetoothClass` / `SetBluetoothClass` | - / `u32` | `u` / `b` |
| `GetDiscoverable` | - | `b` |
| `GetDiscoverableTimeout` | - | `u` (seconds) |
| `SetDiscoverable` | `u32 mode, u32 duration` | `b` | mode: BtDiscMode NonDiscoverable=0, LimitedDiscoverable=1, GeneralDiscoverable=2 (`btif.rs:487-492`). Limited requires 1..=60 s else false (`bluetooth.rs:2346`). duration 0 = no timeout. |
| `IsMultiAdvertisementSupported`, `IsLeExtendedAdvertisingSupported`, `IsWbsSupported`, `IsSwbSupported`, `IsLEAudioSupported` | - | `b` |
| `GetSupportedRoles` | - | `au` (BtAdapterRole Central=0,Peripheral=1,CentralPeripheral=2) |
| `IsCodingFormatSupported` | `y` | `b` |
| `GetDumpsys` | - | `s` |

Connectable/alias/modalias live on `org.chromium.bluetooth.BluetoothQALegacy`
(same path): `GetConnectable`, `SetConnectable(b)->b`, `GetAlias`, `GetModalias`,
`GetHIDReport(addr s, type u, id y)->u(BtStatus)`, `SetHIDReport(s,u,s)->u`,
`SendHIDData(s,s)->u` (`iface_bluetooth.rs:~930-1000`). Adapter "alias" in the
sense of BlueZ `Adapter1.Alias` is `GetName` [U].

Discovery:

| Method | Out | Notes |
|---|---|---|
| `StartDiscovery` | `b` | BR/EDR inquiry only. Returns true if already discovering; if paused, queued. Stack discovery timeout default 12800 ms (`bluetooth.rs:55`). LE scanning is separate (BluetoothGatt scanner) |
| `CancelDiscovery` | `b` | returns false if not discovering |
| `IsDiscovering` | `b` |
| `GetDiscoveryEndMillis` | `t` | ms remaining, 0 if not discovering |

Bonding/pairing:

| Method | In | Out | Notes |
|---|---|---|---|
| `CreateBond` | `a{sv} device, u transport` | `u` BtStatus | transport BtTransport Auto=0,Bredr=1,Le=2 |
| `CancelBondProcess` | device | `b` |
| `RemoveBond` | device | `b` |
| `GetBondedDevices` | - | `aa{sv}` |
| `GetBondState` | device | `u` BtBondState NotBonded=0, Bonding=1, Bonded=2 |
| `SetPin` | device, `b accept`, `ay pin` | `b` | only valid while Bonding (else false) |
| `SetPasskey` | device, `b accept`, `ay passkey` | `b` | **passkey is exactly 4 bytes, native-endian u32** (`u32::from_ne_bytes`); other lengths panic the daemon (`bluetooth.rs:2600-2615`) |
| `SetPairingConfirmation` | device, `b accept` | `b` | SSP numeric comparison / consent |

Remote device queries (all take a device dict `a{sv}`; address is what matters):

| Method | Out |
|---|---|
| `GetRemoteName` | `s` (BDNAME) |
| `GetRemoteAlias` | `s` (RemoteFriendlyName, "" if unset) |
| `SetRemoteAlias(device, s)` | - |
| `GetRemoteType` | `u` BtDeviceType Unknown=0,Bredr=1,Ble=2,Dual=3 |
| `GetRemoteClass` | `u` (0 if unknown) |
| `GetRemoteAppearance` | `q` |
| `GetRemoteConnected` | `b` |
| `GetRemoteWakeAllowed` | `b` |
| `GetRemoteVendorProductInfo` | `a{sv}` {vendor_id_src:y, vendor_id:q, product_id:q, version:q} |
| `GetRemoteAddressType` | `u` BtAddrType Public=0,Random=1,PublicId=2,RandomId=3,Unknown=0xfe,Anonymous=0xff |
| `GetRemoteRSSI` | `n` (i16 carrying i8; `INVALID_RSSI` = 127, `btif.rs:748`) |
| `GetRemoteUuids` | `aay` (cached) |
| `FetchRemoteUuids` | `b` - triggers SDP; result arrives via `OnDevicePropertiesChanged([Uuids])` |
| `GetConnectedDevices` | `aa{sv}` |
| `GetConnectionState` | `u` BtConnectionState NotConnected=0, ConnectedOnly=1, EncryptedBredr=3, EncryptedLe=5, EncryptedBoth=7 |
| `GetProfileConnectionState(uuid ay)` | `u` ProfileConnectionState Disconnected=0..Active=4 (`profiles/mod.rs:7-26`) |
| `IsDualModeAudioSinkDevice(device)` | `b` |
| `SdpSearch(device, uuid)` | `b`, result via `OnSdpSearchComplete` |
| `CreateSdpRecord(record a{sv})` / `RemoveSdpRecord(i32)` | `b` |
| `ConnectAllEnabledProfiles(device)` | `u` BtStatus |
| `DisconnectAllEnabledProfiles(device)` | `b` |

Important gaps relative to BlueZ `Device1`: **no per-profile Connect(UUID)** on the
adapter - connect/disconnect is "all enabled profiles"; per-profile control is via
Media (`Connect`/`Disconnect`), HID is automatic; there is **no Trusted** or
**Blocked** property (admin policy only), no "Paired" other than bond state,
no ManufacturerData/ServiceData (those come in LE scan results through the GATT
scanner callback), no TxPower.  Device RSSI is only a property fetched at
discovery time / by `GetRemoteRSSI`.

Callback `org.chromium.bluetooth.BluetoothCallback` (`iface_bluetooth.rs:82-159`):

| Method | Args |
|---|---|
| `OnAdapterPropertyChanged` | `u BtPropertyType` |
| `OnDevicePropertiesChanged` | `a{sv} device, au props` (BtPropertyType list) |
| `OnAddressChanged` | `s addr` |
| `OnNameChanged` | `s name` |
| `OnDiscoverableChanged` | `b` (true only for GeneralDiscoverable) |
| `OnDeviceFound` | `a{sv} device` |
| `OnDeviceCleared` | `a{sv} device` (device forgotten after discovery) |
| `OnDeviceKeyMissing` | `a{sv} device` |
| `OnDiscoveringChanged` | `b` |
| `OnSspRequest` | `a{sv} device, u cod, u variant, u passkey` (PairingVariant PasskeyConfirmation=0, PasskeyEntry=1, Consent=2, PasskeyNotification=3, Participation=4) |
| `OnPinRequest` | `a{sv} device, u cod, b min_16_digit` |
| `OnPinDisplay` | `a{sv} device, s pincode` |
| `OnBondStateChanged` | `u status (BtStatus), s address, u state (BtBondState)` - note: address, not device dict |
| `OnSdpSearchComplete` | `a{sv} device, ay uuid, aa{sv} records` |
| `OnSdpRecordCreated` | `a{sv} record, i handle` |

BtPropertyType values (`btif.rs:239-255`): BdName=0x01, BdAddr=0x02, Uuids=0x03,
ClassOfDevice=0x04, TypeOfDevice=0x05, AdapterBondedDevices=0x08,
RemoteFriendlyName=0x0A, RemoteRssi=0x0B, LocalLeFeatures=0x0D, Appearance=0x12,
VendorProductInfo=0x13, RemoteAddrType=0x18, Unknown=0xFE.
`OnDevicePropertiesChanged` only carries *which* properties changed; the shim must
re-query via `GetRemote*`. This is the main source of `PropertiesChanged` for BlueZ `Device1`.

Callback `org.chromium.bluetooth.BluetoothConnectionCallback` (`iface_bluetooth.rs:174-193`):
`OnDeviceConnected(device)`, `OnDeviceDisconnected(device)`,
`OnDeviceConnectionFailed(device, u BtStatus)`. These are ACL-level (device
connected), the BlueZ `Device1.Connected` equivalent.

Pairing agent mapping (BlueZ `Agent1` -> Floss): there is no agent
registration in Floss; pairing prompts are delivered via
`OnSspRequest/OnPinRequest/OnPinDisplay` to every registered BluetoothCallback,
and answered with `SetPairingConfirmation/SetPin/SetPasskey`. The shim must
synthesise `Agent1.RequestConfirmation/RequestPinCode/DisplayPasskey/...` calls
itself. Also `BluetoothAdmin.SetAcceptSspRequest` (2.4) exists.

Other interfaces on `.../adapter`:

* `org.chromium.bluetooth.Suspend`: `RegisterCallback(o)->b`, `UnregisterCallback(u)->b`,
  `Suspend(u SuspendType, i32 id)`, `Resume()->b`; callback `SuspendCallback`:
  `OnCallbackRegistered(u)`, `OnSuspendReady(i32)`, `OnResumed(i32)`
  (`iface_bluetooth.rs:~860-905`). SuspendType: NoWakesAllowed=0, AllowWakeFromHid=1, Other=2.
  Not needed for a BlueZ shim.
* `org.chromium.bluetooth.SocketManager`: see 2.6.

### 2.3 BatteryManager and BatteryProviderManager

Path `hciN/battery_manager`, interface `org.chromium.bluetooth.BatteryManager`
(`service/src/iface_battery_manager.rs:39-58`):

| Method | In | Out |
|---|---|---|
| `RegisterBatteryCallback` | `o` | `u` id |
| `UnregisterBatteryCallback` | `u` | `b` |
| `GetBatteryInformation` | `s`-address | `a{sv}` Option<BatterySet> (empty dict = None) |

Callback `org.chromium.bluetooth.BatteryManagerCallback`:
`OnBatteryInfoUpdated(s remote_address, a{sv} BatterySet)`.

`BatterySet` dict (`iface_battery_manager.rs:11-26`): `address: s`,
`source_uuid: s`, `source_info: s`, `batteries: aa{sv}` each `Battery`
`{percentage: u (0-100), variant: s}`. The iface param is a RawAddress string.
Maps to BlueZ `org.bluez.Battery1.Percentage` (use first battery; `variant`
e.g. Left/Right/Case) and the BlueZ `BatteryProvider1`.

`BatteryProviderManager` (`hciN/battery_provider_manager`,
`iface_battery_provider_manager.rs`) lets a client inject battery info:
`RegisterBatteryProvider(o)->u`, `UnregisterBatteryProvider(u)`,
`SetBatteryInfo(u id, a{sv} BatterySet)`, `RemoveBatteryInfo(u id, s addr, s uuid)`;
callback `BatteryProviderCallback.RefreshBatteryInfo()`.

### 2.4 BluetoothAdmin - `org.chromium.bluetooth.BluetoothAdmin`

Path `hciN/admin`; `service/src/iface_bluetooth_admin.rs:45-84`.
Methods: `IsServiceAllowed(ay uuid)->b`, `SetAllowedServices(aay)->b`,
`GetAllowedServices()->aay`, `GetDevicePolicyEffect(device)->a{sv}` (Option<PolicyEffect>,
dict {service_blocked: aay, affected: b}), `SetAcceptSspRequest(b)->b`,
`RegisterAdminPolicyCallback(o)->u`, `UnregisterAdminPolicyCallback(u)->b`.
Callback `org.chromium.bluetooth.AdminPolicyCallback`:
`OnServiceAllowlistChanged(aay)`, `OnDevicePolicyEffectChanged(device, a{sv} Option<PolicyEffect>)`.
Policy persisted to `/var/lib/bluetooth/admin_policy.json` (`service/src/main.rs:41`).
BlueZ analogue: `AdminPolicySet1/Status1` (`AllowedServices`). Not an
equivalent of "Blocked"/"Trusted".

### 2.5 BluetoothGatt - `org.chromium.bluetooth.BluetoothGatt` (summary)

Path `hciN/gatt`; `service/src/iface_bluetooth_gatt.rs:585-989` (989 lines, not
dumped here). Methods (all with the exact D-Bus names):

* Misc: `IsMsftSupported`
* Scanner: `RegisterScannerCallback`, `UnregisterScannerCallback`, `RegisterScanner`,
  `UnregisterScanner`, `StartScan`, `StopScan`, `GetScanSuspendMode`
* Advertising: `RegisterAdvertiserCallback`, `UnregisterAdvertiserCallback`,
  `StartAdvertisingSet`, `StopAdvertisingSet`, `GetOwnAddress`, `EnableAdvertisingSet`,
  `SetAdvertisingData`, `SetRawAdvertisingData`, `SetScanResponseData`,
  `SetAdvertisingParameters`, `SetPeriodicAdvertisingParameters`,
  `SetPeriodicAdvertisingData`, `SetPeriodicAdvertisingEnable`
* Client: `RegisterClient`, `UnregisterClient`, `ClientConnect`, `ClientDisconnect`,
  `RefreshDevice`, `DiscoverServices`, `DiscoverServiceByUuid`,
  `BtifGattcDiscoverServiceByUuid`, `ReadCharacteristic`, `ReadUsingCharacteristicUuid`,
  `WriteCharacteristic`, `ReadDescriptor`, `WriteDescriptor`, `RegisterForNotification`,
  `BeginReliableWrite`, `EndReliableWrite`, `ReadRemoteRssi`, `ConfigureMtu`,
  `ConnectionParameterUpdate`, `ClientSetPreferredPhy`, `ClientReadPhy`
* Server: `RegisterServer`, `UnregisterServer`, `ServerConnect`, `ServerDisconnect`,
  `AddService`, `RemoveService`, `ClearServices`, `SendResponse`, `SendNotification`,
  `ServerSetPreferredPhy`, `ServerReadPhy`

Callback interfaces (names at `iface_bluetooth_gatt.rs:31,148,284,467`):
* `BluetoothGattCallback`: OnClientRegistered, OnClientConnectionState, OnPhyUpdate,
  OnPhyRead, OnSearchComplete, OnCharacteristicRead, OnCharacteristicWrite,
  OnExecuteWrite, OnDescriptorRead, OnDescriptorWrite, OnNotify, OnReadRemoteRssi,
  OnConfigureMtu, OnConnectionUpdated, OnServiceChanged
* `BluetoothGattServerCallback`: OnServerRegistered, OnServerConnectionState,
  OnServiceAdded, OnServiceRemoved, OnCharacteristicReadRequest, OnDescriptorReadRequest,
  OnCharacteristicWriteRequest, OnDescriptorWriteRequest, OnExecuteWrite,
  OnNotificationSent, OnMtuChanged, OnPhyUpdate, OnPhyRead, OnConnectionUpdated,
  OnSubrateChange
* `ScannerCallback`: OnScannerRegistered, OnScanResult, OnAdvertisementFound,
  OnAdvertisementLost, OnSuspendModeChange
* `AdvertisingSetCallback`: OnAdvertisingSetStarted, OnOwnAddressRead,
  OnAdvertisingSetStopped, OnAdvertisingEnabled, OnAdvertisingDataSet,
  OnScanResponseDataSet, OnAdvertisingParametersUpdated,
  OnPeriodicAdvertisingParametersUpdated, OnPeriodicAdvertisingDataSet,
  OnPeriodicAdvertisingEnabled, OnSuspendModeChange

Callback registration semantics here differ: `RegisterClient(...)`-style calls allocate a per-client id delivered asynchronously
via `OnClientRegistered(status, client_id)` and all subsequent calls
(`ClientConnect(client_id, addr, ...)`) are keyed by that id [U: exact arg lists
are in `client/src/dbus_iface.rs:1481-1890` - consult before implementing; not
transcribed here]. GATT is a *client-id* API, unlike BlueZ's object tree: the
shim has to build `GattService1/Characteristic1/Descriptor1` objects from
`OnSearchComplete`.
BlueZ device scanning (LE) via Floss is `RegisterScanner` + `StartScan` with
`ScanSettings{interval,window,scan_type}` and filters (client struct at
`client/src/dbus_iface.rs:408-425`), results in `OnScanResult`.

### 2.6 SocketManager - `org.chromium.bluetooth.SocketManager` (summary)

Path: `hciN/adapter` (same object as Bluetooth!). `iface_bluetooth.rs:~640-800`.
Callback iface: `org.chromium.bluetooth.SocketManagerCallback`:
`OnIncomingSocketReady(a{sv} BluetoothServerSocket, u BtStatus)`,
`OnIncomingSocketClosed(t listener_id, u reason)`,
`OnHandleIncomingConnection(t listener_id, a{sv} BluetoothSocket)`,
`OnOutgoingConnectionResult(t connecting_id, u status, a{sv} Option<BluetoothSocket>)`.
Methods: `RegisterCallback(o)->u`, `UnregisterCallback(u)->b`;
`ListenUsing{Insecure,}L2cap{,Le}Channel(cb)`, `ListenUsing{Insecure,}Rfcomm...`
(`ListenUsingRfcomm(cb, Option<i32> channel, Option<uuid>, Option<name>, Option<i32> flags)`,
`ListenUsing[Insecure]RfcommWithServiceRecord(cb, name s, uuid ay)`),
`Create[Insecure]L2cap[Le]Channel(cb, device, i32 psm)`,
`Create[Insecure]RfcommSocketToServiceRecord(cb, device, uuid)` - all return
`a{sv} SocketResult {status: u BtStatus, id: t}`; `Accept(cb, t id, Option<u32> timeout_ms)->u`,
`Close(cb, t id)->u`.
`BluetoothSocket` dict: {id:t, remote_device:a{sv}, sock_type:u (Rfcomm=1,Sco=2,L2cap=3,L2capLe=4),
flags:i, fd: **unix fd h (optional key)**, port:i, uuid, max_rx_size:i, max_tx_size:i};
`BluetoothServerSocket`: {id, sock_type, flags, psm?, channel?, name?, uuid?}
(`iface_bluetooth.rs:~600-640`). The data fd is a *socket fd inside the dict
variant* (`fd` key), which is the analogue to BlueZ `Profile1.NewConnection(device, fd, props)`:
the shim can implement `ProfileManager1.RegisterProfile` by `ListenUsingRfcomm...`
and then calling `NewConnection` on the BlueZ client with the received fd [U: fd
semantics not tested; `File` args are D-Bus `UNIX_FD`, macro lib.rs:1106-1130].

### 2.7 BluetoothMedia - `org.chromium.bluetooth.BluetoothMedia` (summary)

Path `hciN/media`; `service/src/iface_bluetooth_media.rs:256-511`;
trait `stack/src/bluetooth_media.rs:~100-230`.

Control:
`RegisterCallback(o)->b`, `Initialize()->b`, `IsInitialized()->b`, `Cleanup()->b`;
`Connect(addr s)`, `Disconnect(addr)` (A2DP/AVRCP/HFP profile connect, void);
`ConnectLea/DisconnectLea/ConnectLeaGroupByMemberAddress/DisconnectLeaGroupByMemberAddress/
ConnectVc/DisconnectVc/ConnectCsis/DisconnectCsis(addr)`;
`SetActiveDevice(addr)`, `ResetActiveDevice()`, `SetHfpActiveDevice(addr)`;
`SetAudioConfig(addr, A2dpCodecIndex u, sample_rate i, bits i, channel_mode i)->b`;
`SetVolume(y)` (AVRCP abs volume 0-127), `SetHfpVolume(y, addr)` (0-15);
`GetPresentationPosition()->a{sv}` {remote_delay_report_ns:t, total_bytes_read:t,
data_position_sec:x, data_position_nsec:i};
AVRCP-ish: `SetPlayerPlaybackStatus(s)`, `SetPlayerPosition(x us)`,
`SetPlayerMetadata(a{sv})` (keys `title`,`artist`,`album` : s, `length`: x);
`TriggerDebugDump()`; LE Audio: `GroupSetActive`, `HostStart/StopAudioRequest`,
`PeerStart/StopAudioRequest`, `GetHostPcmConfig`, `GetPeerPcmConfig`,
`GetHostStreamStarted`, `GetPeerStreamStarted`, `Source/SinkMetadataChanged`,
`GetUnicastMonitorModeStatus`, `GetGroupStreamStatus`, `GetGroupStatus`, `SetGroupVolume`.

Callback `org.chromium.bluetooth.BluetoothMediaCallback` (`iface_bluetooth_media.rs:82-170`):
`OnBluetoothAudioDeviceAdded(a{sv} {address,name,a2dp_caps:aa{sv},hfp_cap:i,absolute_volume:b})`,
`OnBluetoothAudioDeviceRemoved(s)`, `OnAbsoluteVolumeSupportedChanged(b)`,
`OnAbsoluteVolumeChanged(y)`, `OnHfpVolumeChanged(y, s)`, `OnHfpAudioDisconnected(s)`,
`OnHfpDebugDump(...)`, `OnLea*` group callbacks (OnLeaGroupConnected,
OnLeaGroupDisconnected, OnLeaGroupStatus, OnLeaGroupNodeStatus, OnLeaAudioConf,
OnLeaUnicastMonitorModeStatus, OnLeaGroupStreamStatus, OnLeaVcConnected,
OnLeaGroupVolumeChanged).

Media is an **initialisation-gated** API: `Initialize()` must be called
(it enables A2DP/AVRCP/HFP profiles in the stack) before devices get audio
profiles. Media object only appears once the stack's Media API is ready [V:
`IsReady(Media)` dispatch].

#### How audio PCM data is exchanged  [V for A2DP socket path; HFP partly U]

Floss does NOT send audio over D-Bus. It runs the audio *HAL* itself:

* A2DP source (host -> headset): `btadapterd` creates a **SOCK_STREAM unix
  socket server at `/var/run/bluetooth/audio/.a2dp_data`** (filesystem
  namespace; `#define A2DP_HOST_DATA_PATH`, `system/audio_hal_interface/a2dp_encoding_uipc.cc:34`,
  created via `UIPC_Open` at `a2dp_encoding_uipc.cc:93`, SOCK_STREAM/
  `ANDROID_SOCKET_NAMESPACE_FILESYSTEM` at `system/udrv/ulinux/uipc.cc:119-146`).
  Mode `chmod 0770`, group `bluetooth-audio` if that group exists (`:92-102`).
  `/var/run` is a symlink to `/run` on modern distros so this is `/run/bluetooth/audio/.a2dp_data`
  (the directory must exist and be writable by the daemon user [U]).
  The audio server (CRAS/PipeWire module) connects as client and writes encoded-input
  PCM frames; the stack reads in the media thread and encodes (SBC/AAC...) [V that the
  stack reads, `A2DP_DATA_READ_POLL_MS`=10 ms; exact PCM framing/codec config is
  obtained via the A2DP UIPC control protocol which is **not** in this file as a
  separate control socket in this tag - the legacy `.a2dp_ctrl` path is not present
  (grepped: no `A2DP_CTRL_PATH`)]; instead control is driven through D-Bus:
* Control flow: client calls `BluetoothMedia.StartAudioRequest(h unix_fd connection_listener) -> b`
  (`iface_bluetooth_media.rs:~385`; stack `bluetooth_media.rs:3697-3716`).
  The fd is stored as `a2dp_audio_connection_listener`; when A2DP `AudioState`
  changes the stack **writes one byte to that fd** and drops it
  (`bluetooth_media.rs:1313-1328`, `write_data_to_listener:698`): `1` = started,
  `0` = not started (also `0` on A2DP disconnect, `:1297-1301`). So the client passes
  one end of a pipe/socketpair and waits for readability. Replacing an
  unresolved listener logs a warning and drops the old one.
  `StopAudioRequest(h)` is symmetrical (suspends stream). Both are rejected with `false`
  when HFP call is active (`a2dp_encoding_uipc.cc:~165-175`, `IsCallIdle`).
  `GetA2dpAudioStarted(addr)->b` polls.
* HFP SCO: `StartScoCall(s addr, b sco_offload, i disabled_codecs (HfpCodecBitId), h connection_listener)->b`,
  `StopScoCall(s addr, h connection_listener)`, `GetHfpAudioFinalCodecs(addr)->y`
  (CVSD=1, mSBC=2, LC3=4; 0 = not started). The same listener-fd pattern
  is used (`hfp_audio_connection_listener`, `bluetooth_media.rs:521`). The
  SCO PCM data path for the non-offload case is by the audio HAL in
  `system/audio_hal_interface/hfp_client_interface_host.cc` (56 lines, little
  implementation) [U: where SCO PCM is exposed on Linux (host SCO socket vs. HAL)
  was not traced; `StartScoCall` with `sco_offload=false` implies the SCO
  data goes through the host and must be read via BluetoothSocket type Sco(2)
  / kernel SCO socket - NOT VERIFIED].
* LE Audio uses `/var/run/bluetooth/audio/.lea_data`
  (`system/audio_hal_interface/le_audio_software_uipc.cc:31`) with D-Bus
  `Host/PeerStartAudioRequest` + `Get*PcmConfig` for config.

Implication for the shim: A2DP audio is the audio server's business (it must
talk to Floss, not BlueZ-MediaTransport1 via D-Bus). BlueZ `MediaTransport1.Acquire`
would have to be implemented by the shim by opening `.a2dp_data` and
`StartAudioRequest`, or by dropping A2DP.

### 2.8 BluetoothTelephony - `org.chromium.bluetooth.BluetoothTelephony`

Path `hciN/telephony`; `service/src/iface_bluetooth_telephony.rs:16-108`.
Methods: `RegisterTelephonyCallback(o)->b`, `SetNetworkAvailable(b)`, `SetRoaming(b)`,
`SetSignalStrength(i)->b`, `SetBatteryLevel(i)->b`, `SetPhoneOpsEnabled(b)`,
`SetMpsQualificationEnabled(b)`, `IncomingCall(s number)->b`, `DialingCall(s)->b`,
`AnswerCall()->b`, `HangupCall()->b`, `SetMemoryCall(Option<s>)->b`,
`SetLastCall(Option<s>)->b`, `ReleaseHeld()->b`, `ReleaseActiveAcceptHeld()->b`,
`HoldActiveAcceptHeld()->b`, `AudioConnect(s addr)->b`, `AudioDisconnect(s addr)`.
Callback `org.chromium.bluetooth.BluetoothTelephonyCallback`:
`OnTelephonyEvent(s addr, y event, y call_state)`.
Maps to BlueZ `org.ofono`/HFP AG, not core BlueZ.

---------------------------------------------------------------------------
## 3. Encoding of devices, addresses, status codes

### Device  [V]
`BluetoothDevice` (`stack/src/bluetooth.rs:332-336`) is projected as `a{sv}`
(`#[dbus_propmap]`, macro lib.rs:640-760; `iface_bluetooth.rs:73-77`):

```
a{sv} {
  "address": Variant(String "AA:BB:CC:DD:EE:FF"),
  "name":    Variant(String)
}
```
Keys are the Rust field names; each value is a `Variant`. Both keys must be
present on input (missing key => `DBusArgError "Key address does not exist"`
=> InvalidArgs). `name` may be an empty string; Floss identifies devices by address only.

### Address  [V]
`RawAddress` = D-Bus `s`, **uppercase hex, colon separated**
(`topshim/src/btif.rs:934-945` Display, `{:02X}`). Parsing accepts any case, requires
exactly 6 `:`-separated fields (`btif.rs:968-985`). BlueZ paths use `dev_AA_BB_...`
so map with replace. Addresses are public/random depending on address type
(`GetRemoteAddressType`); there is no separate address-type property in the dict.

### Bluetooth status  [V]  `BtStatus` (`btif.rs:321-345`), encoded as `u32`
Success=0, Fail=1, NotReady=2, NoMemory=3, Busy=4, Done=5, Unsupported=6,
InvalidParam=7, Unhandled=8, AuthFailure=9, RemoteDeviceDown=10, AuthRejected=11,
JniEnvironmentError=12, JniThreadAttachError=13, WakeLockError=14, Timeout=15,
DeviceNotFound=16, UnexpectedState=17, SocketError=18, Unknown=0xff.
Mapping hints: AuthFailure->`org.bluez.Error.AuthenticationFailed`,
AuthRejected->`AuthenticationRejected`, Timeout->`AuthenticationTimeout`/`ConnectionAttemptFailed`,
RemoteDeviceDown->`ConnectionAttemptFailed`, Busy->`InProgress`, Done->AlreadyExists/AlreadyConnected [U: mapping is my suggestion; semantics of Done in bond/connect not traced].
Most Bluetooth methods return only `bool`, so the failure reason is lost and
only `OnBondStateChanged(status, ...)` / `OnDeviceConnectionFailed(device, status)`
carry a `BtStatus` code.

Other enums, all `u32` on the wire: see tables in 2.2 (BtBondState, BtDeviceType,
BtAddrType, BtConnectionState, PairingVariant, BtTransport, BtDiscMode,
BtAdapterRole). `SocketType`: Rfcomm=1, Sco=2, L2cap=3, L2capLe=4 (`profiles/socket.rs:16-21`).
Note `BtConnectionState` is a bitmask (1=connected, 2=encrypted BR/EDR, 4=encrypted LE).

---------------------------------------------------------------------------
## 4. Unusual points, pitfalls, reusable crates

1. **Callbacks are method calls to the client**, so the shim must be a D-Bus
   *server* on the same connection it uses as client: export the callback
   objects (e.g. with `dbus-crossroads`, as `client/src/callbacks.rs:344-360` does via
   `export_for_rpc`) and add an object manager/handler loop (`conn.start_receive(
   MatchRule::new_method_call(), cr.handle_message)`, `client/src/main.rs:410-420`).
   The callback receiver is the sender's unique name, so the shim must call from the
   same connection that serves the callbacks.
2. **Ordering / reentrancy [U]**: Floss callbacks are queued and issued
   from the stack's tokio runtime (`macro lib.rs:~862-925`), after the method
   that caused them has *already been replied* in typical cases (e.g.
   `CreateBond` returns `BtStatus`, `OnBondStateChanged(Bonding)` follows). But
   there is no guarantee of ordering: e.g. `OnDeviceFound` can arrive
   concurrently with a `GetRemote*` call. The first two are not documented; do not rely
   on strict ordering. Do not block the callback handler on a call back into
   Floss (2 s timeout on both sides; Floss's own `futures::executor::block_on` pattern
   in clients is a known deadlock risk, see comment at `client/src/callbacks.rs:335`).
3. **Callback replies**: Floss awaits each callback reply before sending the
   next one *to the same callback object*, with a 2 s timeout; a slow shim stalls
   that object's queue, not others.
4. **Callbacks are per-object, not per-signal**: no `PropertiesChanged`
   signals exist. Floss emits no D-Bus signals at all except ObjectManager
   `InterfacesAdded/Removed` (via crossroads `set_object_manager_support`).
5. **Adapter daemon restarts**: `ShutDown` aborts the connection; all registered
   callback ids become invalid. The shim must re-register upon `OnHciEnabledChanged`
   and re-appear of `hciN/adapter` (`interface_manager.rs:230-250`).
6. **Option<T>** args are dicts with key `optional_value` (not `maybe`/empty
   array); `i8` is `n`; enums `u32` NOT strings; `Vec<u8>` UUIDs not strings.
   UUID textual form must be converted to 16-byte arrays; Floss displays
   them via `DisplayUuid`.
7. **Logging**: `Logger::Disable` default; adapter log verbosity via
   `Logging` interface (`iface_logging.rs`, `SetDebugLogging(b)` [U]).
8. **Floss version coupling**: no stable API; `GetFlossApiVersion` is the
   only guard. Interface names/methods above are from `android-17.0.0_r2`;
   `unstable_aflags` flag affects behaviours.
9. **Config side effects**: `Manager.Start/Stop/SetFlossEnabled` write config
   (`mgmt/src/config_util.rs`) and `SetFlossEnabled(true)` runs `initctl` and
   migrates BlueZ pairing data (`migrate.rs`) - ChromeOS-only behaviour; don't
   call it from the shim; just use `Start(hci)` [U: whether btmanagerd is usable
   outside ChromeOS in this tag was not tested].

### Reusing the generated proxies as a crate?

* The Floss `client` crate (`client/Cargo.toml`: package `client`,
  only `[[bin]] btclient`, `path = "src/main.rs"`) is **binary-only**; there is no
  `[lib]`, so `dbus_iface.rs` (proxies via `#[generate_dbus_interface_client]`
  and callback exporters via `#[generate_dbus_exporter]`) cannot be depended
  upon directly. It also depends on `btstack`, `bt_topshim` (bindgen+C++ stack,
  pkg-config build scripts) and `manager_service`.
* `mgmt` is a library: package `manager_service` (`mgmt/Cargo.toml`, `mgmt/src/lib.rs`)
  exporting `bluetooth_manager_dbus`, `iface_bluetooth_manager`,
  `dbus_iface` (Suspend proxy only), but pulls in the full
  `btstack` + topshim dependency chain (C++ bindings) - heavy.
* The service-side `service/src/iface_*.rs` live inside binary `btadapterd`.
* The macro/projection crates are plain Rust and reusable: `dbus_projection`
  (`dbus_projection/Cargo.toml`) and `dbus_macros`
  (`dbus_projection/dbus_macros`) provide `#[generate_dbus_interface_client]`,
  `#[generate_dbus_exporter]`, `#[dbus_propmap]`, `generate_dbus_arg!`,
  `ClientDBusProxy`. They need the interface traits + types (from `btstack` /
  `bt_topshim`) to be in scope, so they're hard to use standalone.
* Recommendation: hand-write the shim's proxy layer (`dbus` / `zbus` / `dbus-crossroads`)
  against the signatures in this document; the generated code is mechanical
  (interface name + PascalCase method + positional args). The wire protocol is
  simple; reuse `client/src/dbus_iface.rs` only as a reference for exact argument
  lists (esp. GATT: lines 1481-1890; media: 2680-2940; socket: 2161-2300).
* Other client for reference: `client/src/command_handler.rs` (btclient commands,
  e.g. GATT callback path at lines 1132, 1385); client BluetoothDeviceDBus at
  `client/src/dbus_iface.rs:403-407`.
