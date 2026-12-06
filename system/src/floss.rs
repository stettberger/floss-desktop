//! Backend on top of Floss' D-Bus API (org.chromium.bluetooth*).
//!
//! Signatures follow docs/floss-dbus-api.md (android-17.0.0_r2). Floss
//! delivers events by calling methods on callback objects that the client
//! exports and registers. Our callback objects only forward a [`Note`] into a
//! channel and return at once (Floss waits at most 2 s per call); the
//! [`Floss::run`] task then queries details and produces backend [`Event`]s.

use crate::address::Address;
use crate::backend::{
    AdapterInfo, AddressType, Advertisement, AttStatus, Backend, BoxFut, DeviceInfo, DeviceType, Event, Listen,
    GattService, PairingReply, PairingRequest, WriteKind,
};
use crate::floss_gatt::HciGatt;
use crate::error::{from_bt_status, BluezError, Result};
use log::{debug, info, warn};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Mutex};
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::{interface, proxy, Connection};

/// A Floss `BluetoothDevice`, marshalled as `a{sv}` {address: s, name: s}.
pub type DevDict = HashMap<String, OwnedValue>;

fn dev_dict(addr: Address) -> DevDict {
    let mut d = HashMap::new();
    d.insert("address".to_string(), OwnedValue::try_from(Value::from(addr.to_string())).unwrap());
    d.insert("name".to_string(), OwnedValue::try_from(Value::from(String::new())).unwrap());
    d
}

fn dict_str(d: &DevDict, key: &str) -> Option<String> {
    d.get(key).and_then(|v| String::try_from(v.try_clone().ok()?).ok())
}

fn dict_addr(d: &DevDict) -> Option<Address> {
    dict_str(d, "address")?.parse().ok()
}

fn uuid_string(b: &[u8]) -> Option<String> {
    if b.len() != 16 {
        return None;
    }
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    Some(format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32]))
}

fn uuids(list: Vec<Vec<u8>>) -> Vec<String> {
    list.iter().filter_map(|u| uuid_string(u)).collect()
}

/// HFP audio gateway: the device is a phone.
const HFP_AG_UUID: &str = "0000111f-0000-1000-8000-00805f9b34fb";
/// Floss' HF client (our patch, nix/patches/floss-hf-client.patch).
const HF_CLIENT_SOCKET: &str = "/var/run/bluetooth/audio/.hf_client";

/// Floss' ConnectAllEnabledProfiles leaves out the hands-free role: tell
/// its HF client directly ("connect ADDR" / "disconnect ADDR"). False if
/// it is not there (a Floss without the patch, or the role off).
async fn hf_client(cmd: &str, addr: Address) -> bool {
    use tokio::io::AsyncWriteExt;
    let Ok(mut s) = tokio::net::UnixStream::connect(HF_CLIENT_SOCKET).await else { return false };
    let ok = s.write_all(format!("{cmd} {addr}\n").as_bytes()).await.is_ok();
    // Let the stack read the line before the connection goes away.
    let _ = s.shutdown().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    ok
}

fn floss_err(e: zbus::Error, what: &str) -> BluezError {
    BluezError::Failed(format!("{what}: {e}"))
}

fn check(ok: bool, what: &str) -> Result<()> {
    if ok { Ok(()) } else { Err(BluezError::Failed(format!("{what} rejected by Floss"))) }
}

// ---------------------------------------------------------------------------
// Proxies

#[proxy(
    interface = "org.chromium.bluetooth.Manager",
    default_service = "org.chromium.bluetooth.Manager",
    default_path = "/org/chromium/bluetooth/Manager"
)]
pub trait Manager {
    fn start(&self, hci: i32) -> zbus::Result<()>;
    fn stop(&self, hci: i32) -> zbus::Result<()>;
    fn get_adapter_enabled(&self, hci: i32) -> zbus::Result<bool>;
    fn register_callback(&self, cb: &ObjectPath<'_>) -> zbus::Result<()>;
    fn get_available_adapters(&self) -> zbus::Result<Vec<HashMap<String, OwnedValue>>>;
}

#[proxy(interface = "org.chromium.bluetooth.Bluetooth", default_service = "org.chromium.bluetooth")]
pub trait FlossAdapter {
    fn register_callback(&self, cb: &ObjectPath<'_>) -> zbus::Result<u32>;
    fn register_connection_callback(&self, cb: &ObjectPath<'_>) -> zbus::Result<u32>;
    fn get_address(&self) -> zbus::Result<String>;
    fn get_name(&self) -> zbus::Result<String>;
    fn set_name(&self, name: &str) -> zbus::Result<bool>;
    fn get_bluetooth_class(&self) -> zbus::Result<u32>;
    fn get_discoverable(&self) -> zbus::Result<bool>;
    fn get_discoverable_timeout(&self) -> zbus::Result<u32>;
    fn set_discoverable(&self, mode: u32, duration: u32) -> zbus::Result<bool>;
    fn start_discovery(&self) -> zbus::Result<bool>;
    fn cancel_discovery(&self) -> zbus::Result<bool>;
    fn is_discovering(&self) -> zbus::Result<bool>;
    fn get_uuids(&self) -> zbus::Result<Vec<Vec<u8>>>;

    fn create_bond(&self, device: DevDict, transport: u32) -> zbus::Result<u32>;
    fn cancel_bond_process(&self, device: DevDict) -> zbus::Result<bool>;
    fn remove_bond(&self, device: DevDict) -> zbus::Result<bool>;
    fn get_bonded_devices(&self) -> zbus::Result<Vec<DevDict>>;
    fn get_bond_state(&self, device: DevDict) -> zbus::Result<u32>;
    fn set_pin(&self, device: DevDict, accept: bool, pin: Vec<u8>) -> zbus::Result<bool>;
    fn set_passkey(&self, device: DevDict, accept: bool, passkey: Vec<u8>) -> zbus::Result<bool>;
    fn set_pairing_confirmation(&self, device: DevDict, accept: bool) -> zbus::Result<bool>;

    fn get_remote_name(&self, device: DevDict) -> zbus::Result<String>;
    fn get_remote_alias(&self, device: DevDict) -> zbus::Result<String>;
    fn set_remote_alias(&self, device: DevDict, alias: &str) -> zbus::Result<()>;
    fn get_remote_class(&self, device: DevDict) -> zbus::Result<u32>;
    fn get_remote_appearance(&self, device: DevDict) -> zbus::Result<u16>;
    fn get_remote_connected(&self, device: DevDict) -> zbus::Result<bool>;
    fn get_remote_address_type(&self, device: DevDict) -> zbus::Result<u32>;
    fn get_remote_type(&self, device: DevDict) -> zbus::Result<u32>;
    #[zbus(name = "GetRemoteRSSI")]
    fn get_remote_rssi(&self, device: DevDict) -> zbus::Result<i16>;
    fn get_remote_uuids(&self, device: DevDict) -> zbus::Result<Vec<Vec<u8>>>;
    fn connect_all_enabled_profiles(&self, device: DevDict) -> zbus::Result<u32>;
    fn disconnect_all_enabled_profiles(&self, device: DevDict) -> zbus::Result<bool>;
}

#[proxy(interface = "org.chromium.bluetooth.BluetoothAdmin", default_service = "org.chromium.bluetooth")]
pub trait FlossAdmin {
    fn set_accept_ssp_request(&self, enable: bool) -> zbus::Result<bool>;
}

#[proxy(interface = "org.chromium.bluetooth.BatteryManager", default_service = "org.chromium.bluetooth")]
pub trait BatteryManager {
    fn register_battery_callback(&self, cb: &ObjectPath<'_>) -> zbus::Result<u32>;
    fn get_battery_information(&self, address: &str) -> zbus::Result<HashMap<String, OwnedValue>>;
}

// ---------------------------------------------------------------------------
// Callback objects

#[derive(Debug)]
enum Note {
    HciPresent(i32, bool),
    HciEnabled(i32, bool),
    AdapterChanged(i32),
    DeviceFound(i32, Address),
    DeviceChanged(i32, Address),
    DeviceCleared(i32, Address),
    ConnFailed(i32, Address, u32),
    Ssp { hci: i32, addr: Address, variant: u32, passkey: u32 },
    PinRequest(i32, Address),
    PinDisplay(i32, Address, String),
    BondState { hci: i32, addr: Address, status: u32, state: u32 },
    Battery(i32, Address),
}

struct ManagerCallback {
    tx: mpsc::UnboundedSender<Note>,
}

#[interface(name = "org.chromium.bluetooth.ManagerCallback")]
impl ManagerCallback {
    fn on_hci_device_changed(&self, hci: i32, present: bool) {
        let _ = self.tx.send(Note::HciPresent(hci, present));
    }
    fn on_hci_enabled_changed(&self, hci: i32, enabled: bool) {
        let _ = self.tx.send(Note::HciEnabled(hci, enabled));
    }
    fn on_default_adapter_changed(&self, _hci: i32) {}
}

struct AdapterCallback {
    hci: i32,
    tx: mpsc::UnboundedSender<Note>,
}

impl AdapterCallback {
    fn dev(&self, d: &DevDict, f: impl FnOnce(i32, Address) -> Note) {
        match dict_addr(d) {
            Some(a) => {
                let _ = self.tx.send(f(self.hci, a));
            }
            None => warn!("Floss callback with unparsable device {d:?}"),
        }
    }
}

#[interface(name = "org.chromium.bluetooth.BluetoothCallback")]
impl AdapterCallback {
    fn on_adapter_property_changed(&self, _prop: u32) {
        let _ = self.tx.send(Note::AdapterChanged(self.hci));
    }
    fn on_device_properties_changed(&self, device: DevDict, _props: Vec<u32>) {
        self.dev(&device, Note::DeviceChanged);
    }
    fn on_address_changed(&self, _addr: String) {
        let _ = self.tx.send(Note::AdapterChanged(self.hci));
    }
    fn on_name_changed(&self, _name: String) {
        let _ = self.tx.send(Note::AdapterChanged(self.hci));
    }
    fn on_discoverable_changed(&self, _on: bool) {
        let _ = self.tx.send(Note::AdapterChanged(self.hci));
    }
    fn on_device_found(&self, device: DevDict) {
        self.dev(&device, Note::DeviceFound);
    }
    fn on_device_cleared(&self, device: DevDict) {
        self.dev(&device, Note::DeviceCleared);
    }
    fn on_device_key_missing(&self, device: DevDict) {
        debug!("key missing for {device:?}");
    }
    fn on_discovering_changed(&self, _on: bool) {
        let _ = self.tx.send(Note::AdapterChanged(self.hci));
    }
    fn on_ssp_request(&self, device: DevDict, _cod: u32, variant: u32, passkey: u32) {
        self.dev(&device, |hci, addr| Note::Ssp { hci, addr, variant, passkey });
    }
    fn on_pin_request(&self, device: DevDict, _cod: u32, _min_16_digit: bool) {
        self.dev(&device, Note::PinRequest);
    }
    fn on_pin_display(&self, device: DevDict, pincode: String) {
        self.dev(&device, |h, a| Note::PinDisplay(h, a, pincode));
    }
    fn on_bond_state_changed(&self, status: u32, address: String, state: u32) {
        match address.parse() {
            Ok(addr) => {
                let _ = self.tx.send(Note::BondState { hci: self.hci, addr, status, state });
            }
            Err(e) => warn!("{e}"),
        }
    }
    fn on_sdp_search_complete(&self, _device: DevDict, _uuid: Vec<u8>, _records: Vec<HashMap<String, OwnedValue>>) {}
    fn on_sdp_record_created(&self, _record: HashMap<String, OwnedValue>, _handle: i32) {}
}

struct ConnectionCallback {
    hci: i32,
    tx: mpsc::UnboundedSender<Note>,
}

#[interface(name = "org.chromium.bluetooth.BluetoothConnectionCallback")]
impl ConnectionCallback {
    fn on_device_connected(&self, device: DevDict) {
        if let Some(a) = dict_addr(&device) {
            let _ = self.tx.send(Note::DeviceChanged(self.hci, a));
        }
    }
    fn on_device_disconnected(&self, device: DevDict) {
        if let Some(a) = dict_addr(&device) {
            let _ = self.tx.send(Note::DeviceChanged(self.hci, a));
        }
    }
    fn on_device_connection_failed(&self, device: DevDict, status: u32) {
        debug!("connection to {device:?} failed: {status}");
        if let Some(a) = dict_addr(&device) {
            let _ = self.tx.send(Note::ConnFailed(self.hci, a, status));
        }
    }
}

struct BatteryCallback {
    hci: i32,
    tx: mpsc::UnboundedSender<Note>,
}

#[interface(name = "org.chromium.bluetooth.BatteryManagerCallback")]
impl BatteryCallback {
    fn on_battery_info_updated(&self, address: String, _set: HashMap<String, OwnedValue>) {
        if let Ok(a) = address.parse() {
            let _ = self.tx.send(Note::Battery(self.hci, a));
        }
    }
}

// ---------------------------------------------------------------------------
// The backend

pub struct Floss {
    conn: Connection,
    manager: ManagerProxy<'static>,
    adapters: Mutex<HashMap<i32, FlossAdapterProxy<'static>>>,
    batteries: Mutex<HashMap<i32, BatteryManagerProxy<'static>>>,
    /// GATT client/server and advertising, per adapter (floss_gatt.rs).
    gatt: Mutex<HashMap<i32, Arc<HciGatt>>>,
    /// RFCOMM for ProfileManager1, per adapter (floss_socket.rs).
    sockets: Mutex<HashMap<i32, Arc<crate::floss_socket::HciSockets>>>,
    pan: crate::pan::Pan,
    hf: crate::hf::Hf,
}

const CB_ROOT: &str = "/org/bluez/floss_shim";

impl Floss {
    pub async fn new(conn: Connection) -> zbus::Result<Arc<Self>> {
        let manager = ManagerProxy::new(&conn).await?;
        Ok(Arc::new(Floss {
            conn,
            manager,
            adapters: Mutex::new(HashMap::new()),
            batteries: Mutex::new(HashMap::new()),
            gatt: Mutex::new(HashMap::new()),
            sockets: Mutex::new(HashMap::new()),
            pan: crate::pan::Pan::new(),
            hf: crate::hf::Hf::new(),
        }))
    }

    async fn adapter(&self, hci: i32) -> Result<FlossAdapterProxy<'static>> {
        self.adapters
            .lock()
            .await
            .get(&hci)
            .cloned()
            .ok_or_else(|| BluezError::NotReady(format!("hci{hci} is not powered")))
    }

    async fn gatt(&self, hci: i32) -> Result<Arc<HciGatt>> {
        self.gatt
            .lock()
            .await
            .get(&hci)
            .cloned()
            .ok_or_else(|| BluezError::NotReady(format!("hci{hci} is not powered")))
    }

    async fn sockets(&self, hci: i32) -> Result<Arc<crate::floss_socket::HciSockets>> {
        self.sockets
            .lock()
            .await
            .get(&hci)
            .cloned()
            .ok_or_else(|| BluezError::NotReady(format!("hci{hci} is not powered")))
    }

    /// Registers the manager callback, announces existing adapters and then
    /// turns Floss notifications into events until the connection closes.
    pub async fn run(self: Arc<Self>, events: mpsc::UnboundedSender<Event>) -> zbus::Result<()> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let path = format!("{CB_ROOT}/manager");
        self.conn.object_server().at(path.as_str(), ManagerCallback { tx: tx.clone() }).await?;
        self.manager.register_callback(&ObjectPath::try_from(path.as_str())?).await?;

        // PAN comes over its own socket, see pan.rs.
        let pan = self.clone();
        let pan_events = events.clone();
        let pan_task = tokio::spawn(async move { pan.pan.run(pan_events).await });
        struct AbortOnDrop(tokio::task::JoinHandle<()>);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) { self.0.abort(); }
        }
        let _pan_task = AbortOnDrop(pan_task);
        // So do the phone's calls, see hf.rs.
        let hf = self.clone();
        let hf_events = events.clone();
        let _hf_task = AbortOnDrop(tokio::spawn(async move { hf.hf.run(hf_events).await }));

        for a in self.manager.get_available_adapters().await? {
            let hci = a.get("hci_interface").and_then(|v| i32::try_from(v).ok());
            let enabled = a.get("enabled").and_then(|v| bool::try_from(v).ok()).unwrap_or(false);
            let Some(hci) = hci else { continue };
            let _ = events.send(Event::AdapterAdded(AdapterInfo { hci, ..Default::default() }));
            if enabled {
                if let Err(e) = self.attach(hci, &tx, &events).await {
                    warn!("attaching hci{hci}: {e}");
                }
            }
        }

        while let Some(note) = rx.recv().await {
            debug!("floss: {note:?}");
            if let Err(e) = self.handle(note, &tx, &events).await {
                warn!("handling Floss notification: {e}");
            }
        }
        Ok(())
    }

    /// Called once btadapterd for `hci` is up: create proxies, register
    /// callbacks, publish adapter state and bonded devices.
    async fn attach(
        &self,
        hci: i32,
        tx: &mpsc::UnboundedSender<Note>,
        events: &mpsc::UnboundedSender<Event>,
    ) -> zbus::Result<()> {
        let base = format!("/org/chromium/bluetooth/hci{hci}");
        let adapter = FlossAdapterProxy::builder(&self.conn)
            .path(format!("{base}/adapter"))?
            .build()
            .await?;
        // btadapterd exports its objects shortly after OnHciEnabledChanged.
        let mut tries = 0;
        while let Err(e) = adapter.get_address().await {
            tries += 1;
            if tries > 50 {
                return Err(e);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        let os = self.conn.object_server();
        let cb = format!("{CB_ROOT}/hci{hci}/adapter");
        let ccb = format!("{CB_ROOT}/hci{hci}/connection");
        let bcb = format!("{CB_ROOT}/hci{hci}/battery");
        os.at(cb.as_str(), AdapterCallback { hci, tx: tx.clone() }).await?;
        os.at(ccb.as_str(), ConnectionCallback { hci, tx: tx.clone() }).await?;
        os.at(bcb.as_str(), BatteryCallback { hci, tx: tx.clone() }).await?;
        adapter.register_callback(&ObjectPath::try_from(cb.as_str())?).await?;
        adapter.register_connection_callback(&ObjectPath::try_from(ccb.as_str())?).await?;

        let battery = BatteryManagerProxy::builder(&self.conn)
            .path(format!("{base}/battery_manager"))?
            .build()
            .await?;
        if let Err(e) = battery.register_battery_callback(&ObjectPath::try_from(bcb.as_str())?).await {
            warn!("battery manager: {e}");
        }

        match HciGatt::new(&self.conn, hci, events.clone()).await {
            Ok(g) => {
                self.gatt.lock().await.insert(hci, g);
            }
            Err(e) => warn!("hci{hci}: GATT: {e}"),
        }
        match crate::floss_socket::HciSockets::new(&self.conn, hci, events.clone()).await {
            Ok(s) => {
                self.sockets.lock().await.insert(hci, s);
            }
            Err(e) => warn!("hci{hci}: sockets: {e}"),
        }
        self.adapters.lock().await.insert(hci, adapter.clone());
        self.batteries.lock().await.insert(hci, battery);
        info!("attached to Floss adapter hci{hci}");

        let _ = events.send(Event::AdapterChanged(self.adapter_info(hci, &adapter).await?));
        for d in adapter.get_bonded_devices().await? {
            if let Some(addr) = dict_addr(&d) {
                let device = self.device_info(hci, addr).await;
                let _ = events.send(Event::DeviceFound { hci, device });
            }
        }
        Ok(())
    }

    async fn adapter_info(&self, hci: i32, a: &FlossAdapterProxy<'_>) -> zbus::Result<AdapterInfo> {
        Ok(AdapterInfo {
            hci,
            address: a.get_address().await?.parse().ok(),
            name: a.get_name().await?,
            class: a.get_bluetooth_class().await.unwrap_or(0),
            powered: true,
            discoverable: a.get_discoverable().await.unwrap_or(false),
            discoverable_timeout: a.get_discoverable_timeout().await.unwrap_or(0),
            pairable: true,
            discovering: a.is_discovering().await.unwrap_or(false),
            uuids: uuids(a.get_uuids().await.unwrap_or_default()),
        })
    }

    /// Collects everything BlueZ' Device1 shows. Floss only says *that*
    /// something changed, so this re-queries all of it.
    async fn device_info(&self, hci: i32, addr: Address) -> DeviceInfo {
        let mut d = DeviceInfo::new(addr);
        let Ok(a) = self.adapter(hci).await else { return d };
        let dev = || dev_dict(addr);
        d.name = a.get_remote_name(dev()).await.ok().filter(|s| !s.is_empty());
        d.alias = a.get_remote_alias(dev()).await.ok().filter(|s| !s.is_empty());
        // 0x1F00 ("uncategorized") is what Floss reports for devices that
        // sent no class (LE); bluetoothd shows no Class for those.
        d.class = a.get_remote_class(dev()).await.ok().filter(|c| *c != 0 && *c != 0x1F00);
        d.appearance = a.get_remote_appearance(dev()).await.ok().filter(|c| *c != 0);
        d.connected = a.get_remote_connected(dev()).await.unwrap_or(false);
        // BtDeviceType: Unknown 0, Bredr 1, Ble 2, Dual 3
        d.device_type = match a.get_remote_type(dev()).await.unwrap_or(0) {
            1 => DeviceType::Bredr,
            2 => DeviceType::Le,
            3 => DeviceType::Dual,
            _ => DeviceType::Unknown,
        };
        d.address_type = match a.get_remote_address_type(dev()).await.unwrap_or(0) {
            1 | 3 => AddressType::Random,
            _ => AddressType::Public,
        };
        // 127 is Floss' "invalid"; bonded devices never seen get 0.
        d.rssi = a.get_remote_rssi(dev()).await.ok().filter(|r| *r != 127 && *r != 0);
        d.uuids = uuids(a.get_remote_uuids(dev()).await.unwrap_or_default());
        let bonded = a.get_bond_state(dev()).await.unwrap_or(0) == 2;
        d.paired = bonded;
        d.bonded = bonded;
        if let Some(b) = self.batteries.lock().await.get(&hci) {
            d.battery_percentage = battery_percentage(b.get_battery_information(&addr.to_string()).await.ok());
        }
        d
    }

    async fn handle(
        &self,
        note: Note,
        tx: &mpsc::UnboundedSender<Note>,
        events: &mpsc::UnboundedSender<Event>,
    ) -> zbus::Result<()> {
        let send = |e| {
            let _ = events.send(e);
        };
        match note {
            Note::HciPresent(hci, true) => send(Event::AdapterAdded(AdapterInfo { hci, ..Default::default() })),
            Note::HciPresent(hci, false) => {
                self.adapters.lock().await.remove(&hci);
                send(Event::AdapterRemoved { hci });
            }
            Note::HciEnabled(hci, true) => self.attach(hci, tx, events).await?,
            Note::HciEnabled(hci, false) => {
                let a = self.adapters.lock().await.remove(&hci);
                self.batteries.lock().await.remove(&hci);
                if let Some(s) = self.sockets.lock().await.remove(&hci) {
                    s.detach().await;
                }
                if let Some(g) = self.gatt.lock().await.remove(&hci) {
                    g.detach().await;
                }
                let os = self.conn.object_server();
                for (p, _) in [("adapter", 0), ("connection", 1), ("battery", 2)] {
                    let path = format!("{CB_ROOT}/hci{hci}/{p}");
                    let _ = os.remove::<AdapterCallback, _>(path.as_str()).await;
                    let _ = os.remove::<ConnectionCallback, _>(path.as_str()).await;
                    let _ = os.remove::<BatteryCallback, _>(path.as_str()).await;
                }
                drop(a);
                send(Event::AdapterChanged(AdapterInfo { hci, powered: false, ..Default::default() }));
            }
            Note::AdapterChanged(hci) => {
                if let Ok(a) = self.adapter(hci).await {
                    send(Event::AdapterChanged(self.adapter_info(hci, &a).await?));
                }
            }
            Note::DeviceFound(hci, addr) => {
                let device = self.device_info(hci, addr).await;
                send(Event::DeviceFound { hci, device });
            }
            Note::DeviceChanged(hci, addr) | Note::Battery(hci, addr) => {
                let device = self.device_info(hci, addr).await;
                send(Event::DeviceChanged { hci, device });
            }
            Note::DeviceCleared(hci, addr) => {
                // Bonded devices stay, like in BlueZ; others disappear.
                if !self.device_info(hci, addr).await.paired {
                    send(Event::DeviceRemoved { hci, address: addr });
                }
            }
            Note::Ssp { hci, addr, variant, passkey } => {
                let request = match variant {
                    0 => PairingRequest::Confirm { passkey },
                    1 => PairingRequest::EnterPasskey,
                    3 => PairingRequest::DisplayPasskey { passkey },
                    _ => PairingRequest::Consent, // Consent=2, Participation=4
                };
                send(Event::PairingRequest { hci, address: addr, request });
            }
            Note::PinRequest(hci, addr) => {
                send(Event::PairingRequest { hci, address: addr, request: PairingRequest::EnterPin });
            }
            Note::PinDisplay(hci, addr, pin) => {
                send(Event::PairingRequest { hci, address: addr, request: PairingRequest::DisplayPin { pin } });
            }
            Note::ConnFailed(hci, address, status) => send(Event::ConnectionFailed { hci, address, status }),
            Note::BondState { hci, addr, status, state } => {
                let device = self.device_info(hci, addr).await;
                send(Event::DeviceChanged { hci, device });
                // BtBondState: NotBonded=0, Bonding=1, Bonded=2
                if state != 1 {
                    send(Event::BondFinished { hci, address: addr, status: if state == 2 { 0 } else { status.max(1) } });
                }
            }
        }
        Ok(())
    }
}

/// Picks the first battery's percentage out of an `Option<BatterySet>`
/// (`a{sv}` with `optional_value` → {batteries: aa{sv} [{percentage: u}]}).
fn battery_percentage(info: Option<HashMap<String, OwnedValue>>) -> Option<u8> {
    let set = info?;
    let set: HashMap<String, OwnedValue> = set.get("optional_value")?.try_clone().ok()?.try_into().ok()?;
    let bats: Vec<HashMap<String, OwnedValue>> = set.get("batteries")?.try_clone().ok()?.try_into().ok()?;
    let p = u32::try_from(bats.first()?.get("percentage")?).ok()?;
    Some(p.min(100) as u8)
}

impl Backend for Floss {
    fn set_powered(&self, hci: i32, on: bool) -> BoxFut<'_, ()> {
        Box::pin(async move {
            let r = if on { self.manager.start(hci).await } else { self.manager.stop(hci).await };
            r.map_err(|e| floss_err(e, "Manager.Start/Stop"))
        })
    }

    fn set_alias(&self, hci: i32, name: &str) -> BoxFut<'_, ()> {
        let name = name.to_string();
        Box::pin(async move {
            let ok = self.adapter(hci).await?.set_name(&name).await.map_err(|e| floss_err(e, "SetName"))?;
            check(ok, "SetName")
        })
    }

    fn set_discoverable(&self, hci: i32, on: bool, timeout: u32) -> BoxFut<'_, ()> {
        Box::pin(async move {
            // BtDiscMode: NonDiscoverable=0, GeneralDiscoverable=2
            let mode = if on { 2 } else { 0 };
            let ok = self
                .adapter(hci)
                .await?
                .set_discoverable(mode, timeout)
                .await
                .map_err(|e| floss_err(e, "SetDiscoverable"))?;
            check(ok, "SetDiscoverable")
        })
    }

    fn start_discovery(&self, hci: i32) -> BoxFut<'_, ()> {
        Box::pin(async move {
            let ok = self.adapter(hci).await?.start_discovery().await.map_err(|e| floss_err(e, "StartDiscovery"))?;
            check(ok, "StartDiscovery")
        })
    }

    fn stop_discovery(&self, hci: i32) -> BoxFut<'_, ()> {
        Box::pin(async move {
            let a = self.adapter(hci).await?;
            if !a.is_discovering().await.unwrap_or(false) {
                return Err(BluezError::Failed("No discovery started".into()));
            }
            let ok = a.cancel_discovery().await.map_err(|e| floss_err(e, "CancelDiscovery"))?;
            check(ok, "CancelDiscovery")
        })
    }

    fn set_accept_incoming(&self, hci: i32, on: bool) -> BoxFut<'_, ()> {
        Box::pin(async move {
            self.adapter(hci).await?; // only while powered
            // Floss rejects incoming Just Works and passkey-notification
            // pairing unless this admin policy allows it (bluetooth.rs
            // ssp_request); it is BlueZ' Pairable as far as Floss has one.
            let admin = FlossAdminProxy::builder(&self.conn)
                .path(format!("/org/chromium/bluetooth/hci{hci}/admin"))
                .map_err(|e| floss_err(e, "BluetoothAdmin"))?
                .build()
                .await
                .map_err(|e| floss_err(e, "BluetoothAdmin"))?;
            admin.set_accept_ssp_request(on).await.map_err(|e| floss_err(e, "SetAcceptSspRequest"))?;
            Ok(())
        })
    }

    fn pair(&self, hci: i32, addr: Address) -> BoxFut<'_, ()> {
        Box::pin(async move {
            // BtTransport::Auto = 0
            let status = self
                .adapter(hci)
                .await?
                .create_bond(dev_dict(addr), 0)
                .await
                .map_err(|e| floss_err(e, "CreateBond"))?;
            if status == 0 { Ok(()) } else { Err(from_bt_status(status, "CreateBond")) }
        })
    }

    fn cancel_pairing(&self, hci: i32, addr: Address) -> BoxFut<'_, ()> {
        Box::pin(async move {
            let ok = self
                .adapter(hci)
                .await?
                .cancel_bond_process(dev_dict(addr))
                .await
                .map_err(|e| floss_err(e, "CancelBondProcess"))?;
            check(ok, "CancelBondProcess")
        })
    }

    fn remove_device(&self, hci: i32, addr: Address) -> BoxFut<'_, ()> {
        Box::pin(async move {
            let a = self.adapter(hci).await?;
            if a.get_bond_state(dev_dict(addr)).await.unwrap_or(0) != 0 {
                let ok = a.remove_bond(dev_dict(addr)).await.map_err(|e| floss_err(e, "RemoveBond"))?;
                check(ok, "RemoveBond")?;
            }
            Ok(())
        })
    }

    fn connect(&self, hci: i32, addr: Address) -> BoxFut<'_, ()> {
        Box::pin(async move {
            let a = self.adapter(hci).await?;
            let phone = uuids(a.get_remote_uuids(dev_dict(addr)).await.unwrap_or_default())
                .iter()
                .any(|u| u == HFP_AG_UUID);
            let hf = phone && hf_client("connect", addr).await;
            if hf {
                info!("{addr}: hands-free connect");
            }
            let status = a
                .connect_all_enabled_profiles(dev_dict(addr))
                .await
                .map_err(|e| floss_err(e, "ConnectAllEnabledProfiles"))?;
            // A phone has none of the profiles Floss connects itself.
            if status == 0 || hf { Ok(()) } else { Err(from_bt_status(status, "connect")) }
        })
    }

    fn disconnect(&self, hci: i32, addr: Address) -> BoxFut<'_, ()> {
        Box::pin(async move {
            // Harmless for a device that is no phone.
            hf_client("disconnect", addr).await;
            let ok = self
                .adapter(hci)
                .await?
                .disconnect_all_enabled_profiles(dev_dict(addr))
                .await
                .map_err(|e| floss_err(e, "DisconnectAllEnabledProfiles"))?;
            check(ok, "DisconnectAllEnabledProfiles")
        })
    }

    fn set_device_alias(&self, hci: i32, addr: Address, alias: &str) -> BoxFut<'_, ()> {
        let alias = alias.to_string();
        Box::pin(async move {
            self.adapter(hci)
                .await?
                .set_remote_alias(dev_dict(addr), &alias)
                .await
                .map_err(|e| floss_err(e, "SetRemoteAlias"))
        })
    }

    fn reply_pairing(&self, hci: i32, addr: Address, request: &PairingRequest, reply: PairingReply)
        -> BoxFut<'_, ()> {
        let request = request.clone();
        Box::pin(async move {
            let a = self.adapter(hci).await?;
            let dev = dev_dict(addr);
            let r = match (&request, reply) {
                (PairingRequest::DisplayPasskey { .. } | PairingRequest::DisplayPin { .. }, _) => Ok(true),
                (_, PairingReply::Confirm(ok)) => a.set_pairing_confirmation(dev, ok).await,
                // SetPasskey must get exactly 4 bytes or btadapterd panics.
                (_, PairingReply::Passkey(p)) => a.set_passkey(dev, true, p.to_ne_bytes().to_vec()).await,
                (_, PairingReply::Pin(pin)) => a.set_pin(dev, true, pin.into_bytes()).await,
                (PairingRequest::EnterPin, PairingReply::Reject) => a.set_pin(dev, false, vec![]).await,
                (PairingRequest::EnterPasskey, PairingReply::Reject) => a.set_passkey(dev, false, vec![0; 4]).await,
                (_, PairingReply::Reject) => a.set_pairing_confirmation(dev, false).await,
            };
            check(r.map_err(|e| floss_err(e, "pairing reply"))?, "pairing reply")
        })
    }

    fn gatt_connect(&self, hci: i32, addr: Address, direct: bool) -> BoxFut<'_, ()> {
        Box::pin(async move { self.gatt(hci).await?.connect(addr, direct).await })
    }

    fn gatt_disconnect(&self, hci: i32, addr: Address) -> BoxFut<'_, ()> {
        Box::pin(async move { self.gatt(hci).await?.disconnect(addr).await })
    }

    fn gatt_read(&self, hci: i32, addr: Address, handle: u16, descriptor: bool) -> BoxFut<'_, Vec<u8>> {
        Box::pin(async move { self.gatt(hci).await?.read(addr, handle, descriptor).await })
    }

    fn gatt_write(&self, hci: i32, addr: Address, handle: u16, value: Vec<u8>, kind: WriteKind) -> BoxFut<'_, ()> {
        Box::pin(async move { self.gatt(hci).await?.write(addr, handle, value, kind).await })
    }

    fn gatt_write_descriptor(&self, hci: i32, addr: Address, handle: u16, value: Vec<u8>) -> BoxFut<'_, ()> {
        Box::pin(async move { self.gatt(hci).await?.write_descriptor(addr, handle, value).await })
    }

    fn gatt_register_notify(&self, hci: i32, addr: Address, handle: u16, enable: bool) -> BoxFut<'_, ()> {
        Box::pin(async move { self.gatt(hci).await?.register_notify(addr, handle, enable).await })
    }

    fn server_add_service(&self, hci: i32, service: GattService) -> BoxFut<'_, GattService> {
        Box::pin(async move { self.gatt(hci).await?.add_service(service).await })
    }

    fn server_remove_service(&self, hci: i32, handle: u16) -> BoxFut<'_, ()> {
        Box::pin(async move { self.gatt(hci).await?.remove_service(handle).await })
    }

    fn server_respond(&self, hci: i32, addr: Address, request_id: i32, status: AttStatus, offset: u16, value: Vec<u8>)
        -> BoxFut<'_, ()> {
        Box::pin(async move { self.gatt(hci).await?.respond(addr, request_id, status, offset, value).await })
    }

    fn server_notify(&self, hci: i32, addr: Address, handle: u16, confirm: bool, value: Vec<u8>) -> BoxFut<'_, ()> {
        Box::pin(async move { self.gatt(hci).await?.notify(addr, handle, confirm, value).await })
    }

    fn start_advertising(&self, hci: i32, adv: Advertisement) -> BoxFut<'_, i32> {
        Box::pin(async move { self.gatt(hci).await?.start_advertising(adv).await })
    }

    fn stop_advertising(&self, hci: i32, id: i32) -> BoxFut<'_, ()> {
        Box::pin(async move { self.gatt(hci).await?.stop_advertising(id).await })
    }

    fn pan_connect(&self, addr: Address) -> BoxFut<'_, ()> {
        Box::pin(self.pan.connect(addr))
    }

    fn pan_disconnect(&self, addr: Address) -> BoxFut<'_, ()> {
        Box::pin(self.pan.disconnect(addr))
    }

    fn hf_command(&self, line: String) -> BoxFut<'_, ()> {
        Box::pin(self.hf.send(line))
    }

    fn socket_listen(&self, hci: i32, listen: Listen) -> BoxFut<'_, u64> {
        Box::pin(async move { self.sockets(hci).await?.listen(listen).await })
    }

    fn socket_close(&self, hci: i32, listener: u64) -> BoxFut<'_, ()> {
        Box::pin(async move { self.sockets(hci).await?.close(listener).await })
    }

    fn socket_connect(&self, hci: i32, addr: Address, uuid: String) -> BoxFut<'_, std::os::fd::OwnedFd> {
        Box::pin(async move { self.sockets(hci).await?.connect(addr, &uuid).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_format() {
        let b = [0x00, 0x00, 0x11, 0x0b, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0x80, 0x5f, 0x9b, 0x34, 0xfb];
        assert_eq!(uuid_string(&b).unwrap(), "0000110b-0000-1000-8000-00805f9b34fb");
        assert_eq!(uuid_string(&[1, 2]), None);
    }

    #[test]
    fn device_dict_roundtrip() {
        let a: Address = "AA:BB:CC:DD:EE:FF".parse().unwrap();
        assert_eq!(dict_addr(&dev_dict(a)), Some(a));
    }
}
