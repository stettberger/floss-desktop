//! GATT client, GATT server and advertising sets on top of Floss'
//! `org.chromium.bluetooth.BluetoothGatt` (`/org/chromium/bluetooth/hciN/gatt`).
//!
//! Floss answers almost every GATT call later through a callback object
//! (OnCharacteristicRead, OnServiceAdded, OnAdvertisingSetStarted, ...).
//! [`HciGatt`] keeps a oneshot per outstanding call and the callbacks
//! complete them; whatever nobody waits for (connection changes,
//! notifications, requests to our server) becomes a backend [`Event`].
//! Signatures follow `service/src/iface_bluetooth_gatt.rs`
//! (android-17.0.0_r2): enums are `u32`, addresses strings, UUIDs `ay`,
//! structs `a{sv}`, `Option<T>` an `a{sv}` with "optional_value".

use crate::address::Address;
use crate::backend::{Advertisement, AttStatus, Event, GattCharacteristic, GattDescriptor, GattService, ServerRequest, WriteKind};
use crate::error::{BluezError, Result};
use log::{debug, info, warn};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Mutex};
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::{interface, proxy, Connection};

/// Floss waits for the remote; give it time, but not forever.
const OP_TIMEOUT: Duration = Duration::from_secs(30);
const CB_ROOT: &str = "/org/bluez/floss_shim";
/// BtTransport::Le
const TRANSPORT_LE: u32 = 2;
/// GattWriteRequestStatus::Busy
const WRITE_BUSY: u32 = 2;

type Dict = HashMap<String, OwnedValue>;

#[proxy(interface = "org.chromium.bluetooth.BluetoothGatt", default_service = "org.chromium.bluetooth")]
pub trait FlossGatt {
    fn register_client(&self, app_uuid: &str, callback: &ObjectPath<'_>, eatt: bool) -> zbus::Result<()>;
    fn client_connect(&self, client_id: i32, addr: &str, is_direct: bool, transport: u32, opportunistic: bool, phy: u32)
        -> zbus::Result<()>;
    fn client_disconnect(&self, client_id: i32, addr: &str) -> zbus::Result<()>;
    fn discover_services(&self, client_id: i32, addr: &str) -> zbus::Result<()>;
    fn read_characteristic(&self, client_id: i32, addr: &str, handle: i32, auth_req: i32) -> zbus::Result<()>;
    fn write_characteristic(&self, client_id: i32, addr: &str, handle: i32, write_type: u32, auth_req: i32, value: &[u8])
        -> zbus::Result<u32>;
    fn read_descriptor(&self, client_id: i32, addr: &str, handle: i32, auth_req: i32) -> zbus::Result<()>;
    fn write_descriptor(&self, client_id: i32, addr: &str, handle: i32, auth_req: i32, value: &[u8]) -> zbus::Result<()>;
    fn register_for_notification(&self, client_id: i32, addr: &str, handle: i32, enable: bool) -> zbus::Result<()>;
    fn begin_reliable_write(&self, client_id: i32, addr: &str) -> zbus::Result<()>;
    fn end_reliable_write(&self, client_id: i32, addr: &str, execute: bool) -> zbus::Result<()>;
    fn configure_mtu(&self, client_id: i32, addr: &str, mtu: i32) -> zbus::Result<()>;

    fn register_server(&self, app_uuid: &str, callback: &ObjectPath<'_>, eatt: bool) -> zbus::Result<()>;
    fn add_service(&self, server_id: i32, service: HashMap<&str, Value<'_>>) -> zbus::Result<()>;
    fn remove_service(&self, server_id: i32, handle: i32) -> zbus::Result<()>;
    fn send_response(&self, server_id: i32, addr: &str, request_id: i32, status: u32, offset: i32, value: &[u8])
        -> zbus::Result<bool>;
    fn send_notification(&self, server_id: i32, addr: &str, handle: i32, confirm: bool, value: &[u8])
        -> zbus::Result<bool>;

    fn register_advertiser_callback(&self, callback: &ObjectPath<'_>) -> zbus::Result<u32>;
    #[allow(clippy::too_many_arguments)]
    fn start_advertising_set(
        &self,
        parameters: HashMap<&str, Value<'_>>,
        advertise_data: HashMap<&str, Value<'_>>,
        scan_response: HashMap<&str, Value<'_>>,
        periodic_parameters: HashMap<&str, Value<'_>>,
        periodic_data: HashMap<&str, Value<'_>>,
        duration: i32,
        max_ext_adv_events: i32,
        callback_id: u32,
    ) -> zbus::Result<i32>;
    fn stop_advertising_set(&self, advertiser_id: i32) -> zbus::Result<()>;
    fn set_raw_advertising_data(&self, advertiser_id: i32, data: &[u8]) -> zbus::Result<()>;
}

// ---------------------------------------------------------------------------
// Conversions

fn uuid_string(b: &[u8]) -> String {
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    if h.len() != 32 {
        return h;
    }
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

fn uuid_bytes(s: &str) -> Vec<u8> {
    let hex: String = s.chars().filter(|c| *c != '-').collect();
    (0..hex.len() / 2).filter_map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()).collect()
}

fn get_i32(d: &Dict, k: &str) -> i32 {
    d.get(k).and_then(|v| i32::try_from(v).ok()).unwrap_or(0)
}

fn get_bytes(d: &Dict, k: &str) -> Vec<u8> {
    d.get(k).and_then(|v| Vec::<u8>::try_from(v.try_clone().ok()?).ok()).unwrap_or_default()
}

fn get_dicts(d: &Dict, k: &str) -> Vec<Dict> {
    d.get(k).and_then(|v| Vec::<Dict>::try_from(v.try_clone().ok()?).ok()).unwrap_or_default()
}

/// A Floss BluetoothGattService (as received) into ours.
pub fn service_from_floss(d: &Dict) -> GattService {
    GattService {
        uuid: uuid_string(&get_bytes(d, "uuid")),
        handle: get_i32(d, "instance_id") as u16,
        // GattDbElementType: PrimaryService = 0, SecondaryService = 1
        primary: get_i32(d, "service_type") == 0,
        characteristics: get_dicts(d, "characteristics")
            .iter()
            .map(|c| GattCharacteristic {
                uuid: uuid_string(&get_bytes(c, "uuid")),
                handle: get_i32(c, "instance_id") as u16,
                properties: get_i32(c, "properties") as u8,
                permissions: get_i32(c, "permissions") as u32,
                descriptors: get_dicts(c, "descriptors")
                    .iter()
                    .map(|x| GattDescriptor {
                        uuid: uuid_string(&get_bytes(x, "uuid")),
                        handle: get_i32(x, "instance_id") as u16,
                        permissions: get_i32(x, "permissions") as u32,
                    })
                    .collect(),
            })
            .collect(),
        includes: get_dicts(d, "included_services").iter().map(|s| get_i32(s, "instance_id") as u16).collect(),
    }
}

/// A remote database from OnSearchComplete. Floss reports every service
/// with instance_id 0 (BTA fills attribute_handle only for characteristics,
/// descriptors and include declarations), so the service handle is derived:
/// one before its first include or characteristic declaration, else just
/// after the previous service. Includes are then resolved by UUID.
pub fn remote_services(list: &[Dict]) -> Vec<GattService> {
    let mut out: Vec<GattService> = vec![];
    let mut include_uuids = vec![];
    let mut last = 0u16;
    for d in list {
        let mut s = service_from_floss(d);
        if s.handle == 0 {
            let first = s
                .includes
                .iter()
                .copied()
                .chain(s.characteristics.iter().map(|c| c.handle.saturating_sub(1)))
                .filter(|h| *h > 0)
                .min();
            s.handle = match first {
                Some(h) => h.saturating_sub(1).max(1),
                None => last + 1,
            };
        }
        last = s
            .characteristics
            .iter()
            .flat_map(|c| std::iter::once(c.handle).chain(c.descriptors.iter().map(|x| x.handle)))
            .chain(s.includes.iter().copied())
            .chain(std::iter::once(s.handle))
            .max()
            .unwrap_or(s.handle)
            .max(last);
        include_uuids.push(
            get_dicts(d, "included_services").iter().map(|i| uuid_string(&get_bytes(i, "uuid"))).collect::<Vec<_>>(),
        );
        out.push(s);
    }
    let by_uuid: Vec<(String, u16)> = out.iter().map(|s| (s.uuid.clone(), s.handle)).collect();
    for (s, uuids) in out.iter_mut().zip(include_uuids) {
        s.includes = uuids
            .iter()
            .filter_map(|u| by_uuid.iter().find(|(x, h)| x == u && *h != s.handle).map(|(_, h)| *h))
            .collect();
    }
    out
}

/// Ours into a Floss BluetoothGattService, for AddService.
pub fn service_to_floss(s: &GattService) -> HashMap<&'static str, Value<'static>> {
    let descs = |c: &GattCharacteristic| -> Vec<HashMap<String, Value<'static>>> {
        c.descriptors
            .iter()
            .map(|d| {
                HashMap::from([
                    ("uuid".to_string(), Value::from(uuid_bytes(&d.uuid))),
                    ("instance_id".to_string(), Value::from(d.handle as i32)),
                    ("permissions".to_string(), Value::from(d.permissions as i32)),
                ])
            })
            .collect()
    };
    let chars: Vec<HashMap<String, Value<'static>>> = s
        .characteristics
        .iter()
        .map(|c| {
            HashMap::from([
                ("uuid".to_string(), Value::from(uuid_bytes(&c.uuid))),
                ("instance_id".to_string(), Value::from(c.handle as i32)),
                ("properties".to_string(), Value::from(c.properties as i32)),
                ("permissions".to_string(), Value::from(c.permissions as i32)),
                // 16 as in Android; Floss puts (key_size - 7) into the permissions.
                ("key_size".to_string(), Value::from(16i32)),
                // GattWriteType::Write
                ("write_type".to_string(), Value::from(2u32)),
                ("descriptors".to_string(), Value::from(descs(c))),
            ])
        })
        .collect();
    HashMap::from([
        ("uuid", Value::from(uuid_bytes(&s.uuid))),
        ("instance_id", Value::from(s.handle as i32)),
        ("service_type", Value::from(if s.primary { 0i32 } else { 1 })),
        ("characteristics", Value::from(chars)),
        ("included_services", Value::from(Vec::<HashMap<String, Value<'static>>>::new())),
    ])
}

/// BlueZ error for a failed GATT operation (GattStatus = ATT error codes
/// plus stack codes).
fn att_err(status: u32, what: &str) -> BluezError {
    let msg = format!("{what}: ATT error {status:#04x}");
    match status {
        0x02 | 0x03 => BluezError::NotPermitted(msg),
        0x05 | 0x08 | 0x0c | 0x0f => BluezError::NotAuthorized(msg),
        0x06 => BluezError::NotSupported(msg),
        0x07 => BluezError::InvalidArguments(msg),
        0x0d => BluezError::InvalidArguments(msg),
        _ => BluezError::Failed(msg),
    }
}

fn zerr(e: zbus::Error, what: &str) -> BluezError {
    BluezError::Failed(format!("{what}: {e}"))
}

fn empty_dict() -> HashMap<&'static str, Value<'static>> {
    HashMap::new()
}

// ---------------------------------------------------------------------------
// Waiting for callbacks

#[derive(Default)]
struct Pending {
    client_registered: Option<oneshot::Sender<(u32, i32)>>,
    server_registered: Option<oneshot::Sender<(u32, i32)>>,
    /// (device, handle, descriptor) → (status, value)
    reads: HashMap<(Address, u16, bool), oneshot::Sender<(u32, Vec<u8>)>>,
    writes: HashMap<(Address, u16, bool), oneshot::Sender<u32>>,
    execute: HashMap<Address, oneshot::Sender<u32>>,
    notification_sent: HashMap<Address, oneshot::Sender<u32>>,
    service_added: VecDeque<oneshot::Sender<(u32, GattService)>>,
    service_removed: HashMap<u16, oneshot::Sender<u32>>,
    /// reg_id → (status, advertiser_id)
    adv_started: HashMap<i32, oneshot::Sender<(u32, i32)>>,
    /// OnAdvertisingSetStarted that came before StartAdvertisingSet returned.
    adv_started_early: HashMap<i32, (u32, i32)>,
    adv_data_set: HashMap<i32, oneshot::Sender<u32>>,
    adv_stopping: HashMap<i32, oneshot::Sender<()>>,
}

/// What the callback objects share with the calls waiting for them.
struct Shared {
    hci: i32,
    pending: StdMutex<Pending>,
    events: mpsc::UnboundedSender<Event>,
    proxy: FlossGattProxy<'static>,
    client_id: StdMutex<Option<i32>>,
}

impl Shared {
    fn event(&self, e: Event) {
        let _ = self.events.send(e);
    }

    fn take<K: std::hash::Hash + Eq, V>(
        &self,
        f: impl FnOnce(&mut Pending) -> &mut HashMap<K, oneshot::Sender<V>>,
        k: &K,
    ) -> Option<oneshot::Sender<V>> {
        f(&mut self.pending.lock().unwrap()).remove(k)
    }
}

fn parse_addr(s: &str) -> Option<Address> {
    match s.parse() {
        Ok(a) => Some(a),
        Err(e) => {
            warn!("Floss GATT callback: {e}");
            None
        }
    }
}

struct ClientCallback(Arc<Shared>);

#[interface(name = "org.chromium.bluetooth.BluetoothGattCallback")]
impl ClientCallback {
    fn on_client_registered(&self, status: u32, client_id: i32) {
        if let Some(tx) = self.0.pending.lock().unwrap().client_registered.take() {
            let _ = tx.send((status, client_id));
        }
    }

    fn on_client_connection_state(&self, status: u32, client_id: i32, connected: bool, addr: String) {
        let Some(address) = parse_addr(&addr) else { return };
        debug!("GATT client {client_id}: {address} connected={connected} status={status:#x}");
        let s = &self.0;
        s.event(Event::GattConnection { hci: s.hci, address, connected, status });
        if connected && status == 0 {
            // MTU first, then the services; both answer by callback.
            let s = s.clone();
            tokio::spawn(async move {
                if let Err(e) = s.proxy.configure_mtu(client_id, &addr, 517).await {
                    debug!("ConfigureMtu: {e}");
                }
                if let Err(e) = s.proxy.discover_services(client_id, &addr).await {
                    warn!("DiscoverServices: {e}");
                }
            });
        }
    }

    fn on_phy_update(&self, _addr: String, _tx: u32, _rx: u32, _status: u32) {}
    fn on_phy_read(&self, _addr: String, _tx: u32, _rx: u32, _status: u32) {}

    fn on_search_complete(&self, addr: String, services: Vec<Dict>, status: u32) {
        let Some(address) = parse_addr(&addr) else { return };
        if status != 0 {
            warn!("{address}: service discovery failed ({status:#x})");
        }
        log::trace!("{address}: search complete: {services:?}");
        let services = remote_services(&services);
        self.0.event(Event::GattServices { hci: self.0.hci, address, services });
    }

    fn on_characteristic_read(&self, addr: String, status: u32, handle: i32, value: Vec<u8>) {
        let Some(a) = parse_addr(&addr) else { return };
        if let Some(tx) = self.0.take(|p| &mut p.reads, &(a, handle as u16, false)) {
            let _ = tx.send((status, value));
        }
    }

    fn on_characteristic_write(&self, addr: String, status: u32, handle: i32) {
        let Some(a) = parse_addr(&addr) else { return };
        if let Some(tx) = self.0.take(|p| &mut p.writes, &(a, handle as u16, false)) {
            let _ = tx.send(status);
        }
    }

    fn on_execute_write(&self, addr: String, status: u32) {
        let Some(a) = parse_addr(&addr) else { return };
        if let Some(tx) = self.0.take(|p| &mut p.execute, &a) {
            let _ = tx.send(status);
        }
    }

    fn on_descriptor_read(&self, addr: String, status: u32, handle: i32, value: Vec<u8>) {
        let Some(a) = parse_addr(&addr) else { return };
        if let Some(tx) = self.0.take(|p| &mut p.reads, &(a, handle as u16, true)) {
            let _ = tx.send((status, value));
        }
    }

    fn on_descriptor_write(&self, addr: String, status: u32, handle: i32) {
        let Some(a) = parse_addr(&addr) else { return };
        if let Some(tx) = self.0.take(|p| &mut p.writes, &(a, handle as u16, true)) {
            let _ = tx.send(status);
        }
    }

    fn on_notify(&self, addr: String, handle: i32, value: Vec<u8>) {
        let Some(address) = parse_addr(&addr) else { return };
        self.0.event(Event::GattNotification { hci: self.0.hci, address, handle: handle as u16, value });
    }

    fn on_read_remote_rssi(&self, _addr: String, _rssi: i32, _status: u32) {}

    fn on_configure_mtu(&self, addr: String, mtu: i32, status: u32) {
        let Some(address) = parse_addr(&addr) else { return };
        if status == 0 {
            self.0.event(Event::GattMtu { hci: self.0.hci, address, mtu: mtu as u16 });
        }
    }

    fn on_connection_updated(&self, _addr: String, _interval: i32, _latency: i32, _timeout: i32, _status: u32) {}

    fn on_service_changed(&self, addr: String) {
        let Some(address) = parse_addr(&addr) else { return };
        info!("{address}: services changed, discovering again");
        let s = self.0.clone();
        tokio::spawn(async move {
            let id = *s.client_id.lock().unwrap();
            if let Some(id) = id {
                let _ = s.proxy.discover_services(id, &addr).await;
            }
        });
    }
}

struct ServerCallback(Arc<Shared>);

#[interface(name = "org.chromium.bluetooth.BluetoothGattServerCallback")]
impl ServerCallback {
    fn on_server_registered(&self, status: u32, server_id: i32) {
        if let Some(tx) = self.0.pending.lock().unwrap().server_registered.take() {
            let _ = tx.send((status, server_id));
        }
    }

    fn on_server_connection_state(&self, _server_id: i32, connected: bool, addr: String) {
        let Some(address) = parse_addr(&addr) else { return };
        self.0.event(Event::GattServerConnection { hci: self.0.hci, address, connected });
    }

    fn on_service_added(&self, status: u32, service: Dict) {
        if let Some(tx) = self.0.pending.lock().unwrap().service_added.pop_front() {
            let _ = tx.send((status, service_from_floss(&service)));
        }
    }

    fn on_service_removed(&self, status: u32, handle: i32) {
        if let Some(tx) = self.0.take(|p| &mut p.service_removed, &(handle as u16)) {
            let _ = tx.send(status);
        }
    }

    fn on_characteristic_read_request(&self, addr: String, trans_id: i32, offset: i32, _is_long: bool, handle: i32) {
        self.request(&addr, trans_id, ServerRequest::Read { handle: handle as u16, offset: offset as u16 });
    }

    fn on_descriptor_read_request(&self, addr: String, trans_id: i32, offset: i32, _is_long: bool, handle: i32) {
        self.request(&addr, trans_id, ServerRequest::Read { handle: handle as u16, offset: offset as u16 });
    }

    #[allow(clippy::too_many_arguments)]
    fn on_characteristic_write_request(
        &self,
        addr: String,
        trans_id: i32,
        offset: i32,
        _len: i32,
        is_prep: bool,
        need_rsp: bool,
        handle: i32,
        value: Vec<u8>,
    ) {
        let request =
            ServerRequest::Write { handle: handle as u16, offset: offset as u16, value, need_response: need_rsp, prepare: is_prep };
        self.request(&addr, trans_id, request);
    }

    #[allow(clippy::too_many_arguments)]
    fn on_descriptor_write_request(
        &self,
        addr: String,
        trans_id: i32,
        offset: i32,
        _len: i32,
        is_prep: bool,
        need_rsp: bool,
        handle: i32,
        value: Vec<u8>,
    ) {
        let request =
            ServerRequest::Write { handle: handle as u16, offset: offset as u16, value, need_response: need_rsp, prepare: is_prep };
        self.request(&addr, trans_id, request);
    }

    fn on_execute_write(&self, addr: String, trans_id: i32, exec_write: bool) {
        self.request(&addr, trans_id, ServerRequest::Execute { execute: exec_write });
    }

    fn on_notification_sent(&self, addr: String, status: u32) {
        let Some(a) = parse_addr(&addr) else { return };
        if let Some(tx) = self.0.take(|p| &mut p.notification_sent, &a) {
            let _ = tx.send(status);
        }
    }

    fn on_mtu_changed(&self, addr: String, mtu: i32) {
        let Some(address) = parse_addr(&addr) else { return };
        self.0.event(Event::GattServerMtu { hci: self.0.hci, address, mtu: mtu as u16 });
    }

    fn on_phy_update(&self, _addr: String, _tx: u32, _rx: u32, _status: u32) {}
    fn on_phy_read(&self, _addr: String, _tx: u32, _rx: u32, _status: u32) {}
    fn on_connection_updated(&self, _addr: String, _interval: i32, _latency: i32, _timeout: i32, _status: u32) {}
    fn on_subrate_change(&self, _addr: String, _factor: i32, _latency: i32, _cont: i32, _timeout: i32, _status: u32) {}
}

impl ServerCallback {
    fn request(&self, addr: &str, request_id: i32, request: ServerRequest) {
        let Some(address) = parse_addr(addr) else { return };
        self.0.event(Event::GattServerRequest { hci: self.0.hci, address, request_id, request });
    }
}

struct AdvertiserCallback(Arc<Shared>);

#[interface(name = "org.chromium.bluetooth.AdvertisingSetCallback")]
impl AdvertiserCallback {
    fn on_advertising_set_started(&self, reg_id: i32, advertiser_id: i32, _tx_power: i32, status: u32) {
        let mut p = self.0.pending.lock().unwrap();
        match p.adv_started.remove(&reg_id) {
            Some(tx) => {
                let _ = tx.send((status, advertiser_id));
            }
            None => {
                p.adv_started_early.insert(reg_id, (status, advertiser_id));
            }
        }
    }

    fn on_own_address_read(&self, _advertiser_id: i32, _address_type: i32, _address: String) {}

    fn on_advertising_set_stopped(&self, advertiser_id: i32) {
        match self.0.take(|p| &mut p.adv_stopping, &advertiser_id) {
            Some(tx) => {
                let _ = tx.send(());
            }
            // Not asked for: tell BlueZ' client.
            None => self.0.event(Event::AdvertisingStopped { hci: self.0.hci, id: advertiser_id }),
        }
    }

    fn on_advertising_enabled(&self, advertiser_id: i32, enable: bool, status: u32) {
        debug!("advertising set {advertiser_id}: enabled={enable} status={status}");
    }

    fn on_advertising_data_set(&self, advertiser_id: i32, status: u32) {
        if let Some(tx) = self.0.take(|p| &mut p.adv_data_set, &advertiser_id) {
            let _ = tx.send(status);
        }
    }

    fn on_scan_response_data_set(&self, _advertiser_id: i32, _status: u32) {}
    fn on_advertising_parameters_updated(&self, _advertiser_id: i32, _tx_power: i32, _status: u32) {}
    fn on_periodic_advertising_parameters_updated(&self, _advertiser_id: i32, _status: u32) {}
    fn on_periodic_advertising_data_set(&self, _advertiser_id: i32, _status: u32) {}
    fn on_periodic_advertising_enabled(&self, _advertiser_id: i32, _enable: bool, _status: u32) {}
    fn on_suspend_mode_change(&self, _mode: u32) {}
}

// ---------------------------------------------------------------------------
// Per adapter

pub struct HciGatt {
    shared: Arc<Shared>,
    conn: Connection,
    /// Registrations happen on first use and only once.
    client: Mutex<Option<i32>>,
    server: Mutex<Option<i32>>,
    advertiser: Mutex<Option<u32>>,
    /// One GATT operation per device at a time (and one AddService).
    device_locks: StdMutex<HashMap<Address, Arc<Mutex<()>>>>,
    add_lock: Mutex<()>,
}

async fn wait<T>(rx: oneshot::Receiver<T>, what: &str) -> Result<T> {
    match tokio::time::timeout(OP_TIMEOUT, rx).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(_)) => Err(BluezError::Failed(format!("{what}: aborted"))),
        Err(_) => Err(BluezError::Failed(format!("{what}: no answer from Floss"))),
    }
}

fn app_uuid(hci: i32, kind: u8) -> String {
    // Unique per process: Floss keys registrations by this UUID.
    let pid = std::process::id();
    format!("f1055b1e-{kind:02x}{hci:02x}-4000-8000-{pid:012x}")
}

impl HciGatt {
    pub async fn new(conn: &Connection, hci: i32, events: mpsc::UnboundedSender<Event>) -> zbus::Result<Arc<HciGatt>> {
        let proxy = FlossGattProxy::builder(conn).path(format!("/org/chromium/bluetooth/hci{hci}/gatt"))?.build().await?;
        let shared = Arc::new(Shared {
            hci,
            pending: StdMutex::new(Pending::default()),
            events,
            proxy,
            client_id: StdMutex::new(None),
        });
        let os = conn.object_server();
        os.at(format!("{CB_ROOT}/hci{hci}/gatt"), ClientCallback(shared.clone())).await?;
        os.at(format!("{CB_ROOT}/hci{hci}/gatt_server"), ServerCallback(shared.clone())).await?;
        os.at(format!("{CB_ROOT}/hci{hci}/advertiser"), AdvertiserCallback(shared.clone())).await?;
        Ok(Arc::new(HciGatt {
            shared,
            conn: conn.clone(),
            client: Mutex::new(None),
            server: Mutex::new(None),
            advertiser: Mutex::new(None),
            device_locks: StdMutex::new(HashMap::new()),
            add_lock: Mutex::new(()),
        }))
    }

    pub async fn detach(&self) {
        let os = self.conn.object_server();
        let hci = self.shared.hci;
        let _ = os.remove::<ClientCallback, _>(format!("{CB_ROOT}/hci{hci}/gatt")).await;
        let _ = os.remove::<ServerCallback, _>(format!("{CB_ROOT}/hci{hci}/gatt_server")).await;
        let _ = os.remove::<AdvertiserCallback, _>(format!("{CB_ROOT}/hci{hci}/advertiser")).await;
    }

    fn proxy(&self) -> &FlossGattProxy<'static> {
        &self.shared.proxy
    }

    fn lock_for(&self, addr: Address) -> Arc<Mutex<()>> {
        self.device_locks.lock().unwrap().entry(addr).or_default().clone()
    }

    async fn client_id(&self) -> Result<i32> {
        let mut c = self.client.lock().await;
        if let Some(id) = *c {
            return Ok(id);
        }
        let (tx, rx) = oneshot::channel();
        self.shared.pending.lock().unwrap().client_registered = Some(tx);
        let path = format!("{CB_ROOT}/hci{}/gatt", self.shared.hci);
        self.proxy()
            .register_client(&app_uuid(self.shared.hci, 1), &ObjectPath::try_from(path.as_str()).unwrap(), false)
            .await
            .map_err(|e| zerr(e, "RegisterClient"))?;
        let (status, id) = wait(rx, "RegisterClient").await?;
        if status != 0 {
            return Err(att_err(status, "RegisterClient"));
        }
        info!("hci{}: GATT client {id}", self.shared.hci);
        *c = Some(id);
        *self.shared.client_id.lock().unwrap() = Some(id);
        Ok(id)
    }

    async fn server_id(&self) -> Result<i32> {
        let mut s = self.server.lock().await;
        if let Some(id) = *s {
            return Ok(id);
        }
        let (tx, rx) = oneshot::channel();
        self.shared.pending.lock().unwrap().server_registered = Some(tx);
        let path = format!("{CB_ROOT}/hci{}/gatt_server", self.shared.hci);
        self.proxy()
            .register_server(&app_uuid(self.shared.hci, 2), &ObjectPath::try_from(path.as_str()).unwrap(), false)
            .await
            .map_err(|e| zerr(e, "RegisterServer"))?;
        let (status, id) = wait(rx, "RegisterServer").await?;
        if status != 0 {
            return Err(att_err(status, "RegisterServer"));
        }
        info!("hci{}: GATT server {id}", self.shared.hci);
        *s = Some(id);
        Ok(id)
    }

    async fn advertiser_id(&self) -> Result<u32> {
        let mut a = self.advertiser.lock().await;
        if let Some(id) = *a {
            return Ok(id);
        }
        let path = format!("{CB_ROOT}/hci{}/advertiser", self.shared.hci);
        let id = self
            .proxy()
            .register_advertiser_callback(&ObjectPath::try_from(path.as_str()).unwrap())
            .await
            .map_err(|e| zerr(e, "RegisterAdvertiserCallback"))?;
        *a = Some(id);
        Ok(id)
    }

    // --- client

    pub async fn connect(&self, addr: Address, direct: bool) -> Result<()> {
        let id = self.client_id().await?;
        // PHY 1M; Floss ignores it.
        self.proxy()
            .client_connect(id, &addr.to_string(), direct, TRANSPORT_LE, !direct, 1)
            .await
            .map_err(|e| zerr(e, "ClientConnect"))
    }

    pub async fn disconnect(&self, addr: Address) -> Result<()> {
        let id = self.client_id().await?;
        self.proxy().client_disconnect(id, &addr.to_string()).await.map_err(|e| zerr(e, "ClientDisconnect"))
    }

    pub async fn read(&self, addr: Address, handle: u16, descriptor: bool) -> Result<Vec<u8>> {
        let id = self.client_id().await?;
        let lock = self.lock_for(addr);
        let _g = lock.lock().await;
        let (tx, rx) = oneshot::channel();
        self.shared.pending.lock().unwrap().reads.insert((addr, handle, descriptor), tx);
        let a = addr.to_string();
        let r = if descriptor {
            self.proxy().read_descriptor(id, &a, handle as i32, 0).await
        } else {
            self.proxy().read_characteristic(id, &a, handle as i32, 0).await
        };
        if let Err(e) = r {
            self.shared.pending.lock().unwrap().reads.remove(&(addr, handle, descriptor));
            return Err(zerr(e, "Read"));
        }
        let res = wait(rx, "Read").await;
        self.shared.pending.lock().unwrap().reads.remove(&(addr, handle, descriptor));
        let (status, value) = res?;
        if status != 0 {
            return Err(att_err(status, "Read"));
        }
        Ok(value)
    }

    pub async fn write(&self, addr: Address, handle: u16, value: Vec<u8>, kind: WriteKind) -> Result<()> {
        let id = self.client_id().await?;
        let lock = self.lock_for(addr);
        let _g = lock.lock().await;
        let a = addr.to_string();
        if kind == WriteKind::Reliable {
            self.proxy().begin_reliable_write(id, &a).await.map_err(|e| zerr(e, "BeginReliableWrite"))?;
        }
        // GattWriteType: WriteNoRsp = 1, Write = 2
        let wt = if kind == WriteKind::Command { 1 } else { 2 };
        let result = self.write_one(id, addr, handle, wt, &value).await;
        if kind == WriteKind::Reliable {
            let (tx, rx) = oneshot::channel();
            self.shared.pending.lock().unwrap().execute.insert(addr, tx);
            self.proxy().end_reliable_write(id, &a, result.is_ok()).await.map_err(|e| zerr(e, "EndReliableWrite"))?;
            let status = wait(rx, "ExecuteWrite").await;
            self.shared.pending.lock().unwrap().execute.remove(&addr);
            result?;
            let status = status?;
            if status != 0 {
                return Err(att_err(status, "ExecuteWrite"));
            }
            return Ok(());
        }
        result
    }

    async fn write_one(&self, id: i32, addr: Address, handle: u16, write_type: u32, value: &[u8]) -> Result<()> {
        let key = (addr, handle, false);
        let a = addr.to_string();
        let mut tries = 0;
        let rx = loop {
            let (tx, rx) = oneshot::channel();
            self.shared.pending.lock().unwrap().writes.insert(key, tx);
            let st = self
                .proxy()
                .write_characteristic(id, &a, handle as i32, write_type, 0, value)
                .await
                .map_err(|e| zerr(e, "WriteCharacteristic"));
            match st {
                Ok(0) => break rx,
                // Another client of Floss holds the write permit.
                Ok(WRITE_BUSY) if tries < 20 => {
                    tries += 1;
                    self.shared.pending.lock().unwrap().writes.remove(&key);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Ok(s) => {
                    self.shared.pending.lock().unwrap().writes.remove(&key);
                    return Err(BluezError::Failed(format!("WriteCharacteristic: request status {s}")));
                }
                Err(e) => {
                    self.shared.pending.lock().unwrap().writes.remove(&key);
                    return Err(e);
                }
            }
        };
        let res = wait(rx, "Write").await;
        self.shared.pending.lock().unwrap().writes.remove(&key);
        match res? {
            0 => Ok(()),
            s => Err(att_err(s, "Write")),
        }
    }

    pub async fn write_descriptor(&self, addr: Address, handle: u16, value: Vec<u8>) -> Result<()> {
        let id = self.client_id().await?;
        let lock = self.lock_for(addr);
        let _g = lock.lock().await;
        let key = (addr, handle, true);
        let (tx, rx) = oneshot::channel();
        self.shared.pending.lock().unwrap().writes.insert(key, tx);
        if let Err(e) = self.proxy().write_descriptor(id, &addr.to_string(), handle as i32, 0, &value).await {
            self.shared.pending.lock().unwrap().writes.remove(&key);
            return Err(zerr(e, "WriteDescriptor"));
        }
        let res = wait(rx, "WriteDescriptor").await;
        self.shared.pending.lock().unwrap().writes.remove(&key);
        match res? {
            0 => Ok(()),
            s => Err(att_err(s, "WriteDescriptor")),
        }
    }

    pub async fn register_notify(&self, addr: Address, handle: u16, enable: bool) -> Result<()> {
        let id = self.client_id().await?;
        self.proxy()
            .register_for_notification(id, &addr.to_string(), handle as i32, enable)
            .await
            .map_err(|e| zerr(e, "RegisterForNotification"))
    }

    // --- server

    pub async fn add_service(&self, service: GattService) -> Result<GattService> {
        let id = self.server_id().await?;
        let _g = self.add_lock.lock().await;
        let (tx, rx) = oneshot::channel();
        self.shared.pending.lock().unwrap().service_added.push_back(tx);
        if let Err(e) = self.proxy().add_service(id, service_to_floss(&service)).await {
            self.shared.pending.lock().unwrap().service_added.pop_back();
            return Err(zerr(e, "AddService"));
        }
        let (status, added) = wait(rx, "AddService").await?;
        if status != 0 {
            return Err(att_err(status, "AddService"));
        }
        Ok(added)
    }

    pub async fn remove_service(&self, handle: u16) -> Result<()> {
        let id = self.server_id().await?;
        let (tx, rx) = oneshot::channel();
        self.shared.pending.lock().unwrap().service_removed.insert(handle, tx);
        self.proxy().remove_service(id, handle as i32).await.map_err(|e| zerr(e, "RemoveService"))?;
        let _ = wait(rx, "RemoveService").await;
        self.shared.pending.lock().unwrap().service_removed.remove(&handle);
        Ok(())
    }

    pub async fn respond(&self, addr: Address, request_id: i32, status: AttStatus, offset: u16, value: Vec<u8>) -> Result<()> {
        let id = self.server_id().await?;
        let ok = self
            .proxy()
            .send_response(id, &addr.to_string(), request_id, status as u32, offset as i32, &value)
            .await
            .map_err(|e| zerr(e, "SendResponse"))?;
        if ok { Ok(()) } else { Err(BluezError::Failed("SendResponse rejected by Floss".into())) }
    }

    pub async fn notify(&self, addr: Address, handle: u16, confirm: bool, value: Vec<u8>) -> Result<()> {
        let id = self.server_id().await?;
        let lock = self.lock_for(addr);
        let _g = lock.lock().await;
        let (tx, rx) = oneshot::channel();
        self.shared.pending.lock().unwrap().notification_sent.insert(addr, tx);
        let ok = self
            .proxy()
            .send_notification(id, &addr.to_string(), handle as i32, confirm, &value)
            .await
            .map_err(|e| zerr(e, "SendNotification"))?;
        if !ok {
            self.shared.pending.lock().unwrap().notification_sent.remove(&addr);
            return Err(BluezError::NotConnected("SendNotification: not connected".into()));
        }
        // The next one only after this went out.
        let res = wait(rx, "SendNotification").await;
        self.shared.pending.lock().unwrap().notification_sent.remove(&addr);
        match res? {
            0 => Ok(()),
            s => Err(att_err(s, "SendNotification")),
        }
    }

    // --- advertising

    pub async fn start_advertising(&self, adv: Advertisement) -> Result<i32> {
        let cb = self.advertiser_id().await?;
        let params: HashMap<&str, Value<'_>> = HashMap::from([
            // LeDiscMode: NonDiscoverable = 1, GeneralDiscoverable = 3
            ("discoverable", Value::from(if adv.discoverable { 3u32 } else { 1 })),
            ("connectable", Value::from(adv.connectable)),
            ("scannable", Value::from(adv.connectable)),
            ("is_legacy", Value::from(adv.legacy)),
            ("is_anonymous", Value::from(false)),
            ("include_tx_power", Value::from(false)),
            ("primary_phy", Value::from(1u32)),
            ("secondary_phy", Value::from(adv.secondary_phy as u32)),
            ("interval", Value::from(adv.interval as i32)),
            ("tx_power_level", Value::from(adv.tx_power as i32)),
            // Default: public, or random with privacy on.
            ("own_address_type", Value::from(-1i32)),
        ]);
        // Started with empty data, then replaced by ours (raw): Floss'
        // structured data has no field for a local name of our choosing.
        let data: HashMap<&str, Value<'_>> = HashMap::from([
            ("service_uuids", Value::from(Vec::<Vec<u8>>::new())),
            ("solicit_uuids", Value::from(Vec::<Vec<u8>>::new())),
            ("transport_discovery_data", Value::from(Vec::<Vec<u8>>::new())),
            ("manufacturer_data", Value::from(HashMap::<u16, Vec<u8>>::new())),
            ("service_data", Value::from(HashMap::<String, Vec<u8>>::new())),
            ("include_tx_power_level", Value::from(false)),
            ("include_device_name", Value::from(false)),
        ]);
        let reg = self
            .proxy()
            .start_advertising_set(params, data, empty_dict(), empty_dict(), empty_dict(), 0, 0, cb)
            .await
            .map_err(|e| zerr(e, "StartAdvertisingSet"))?;
        if reg < 0 {
            return Err(BluezError::Failed("StartAdvertisingSet rejected by Floss".into()));
        }
        let (tx, rx) = oneshot::channel();
        {
            // The callback may have come before the reply was handled.
            let mut p = self.shared.pending.lock().unwrap();
            match p.adv_started_early.remove(&reg) {
                Some(r) => {
                    let _ = tx.send(r);
                }
                None => {
                    p.adv_started.insert(reg, tx);
                }
            }
        }
        let (status, adv_id) = wait(rx, "OnAdvertisingSetStarted").await?;
        if status != 0 {
            // AdvertisingStatus: DataTooLarge 1, TooManyAdvertisers 2, ...
            return Err(match status {
                1 => BluezError::InvalidArguments("advertising data too long".into()),
                2 => BluezError::NotPermitted("Maximum advertisements reached".into()),
                5 => BluezError::NotSupported("advertising feature unsupported".into()),
                s => BluezError::Failed(format!("advertising failed (status {s})")),
            });
        }
        if !adv.data.is_empty() {
            let (tx, rx) = oneshot::channel();
            self.shared.pending.lock().unwrap().adv_data_set.insert(adv_id, tx);
            self.proxy().set_raw_advertising_data(adv_id, &adv.data).await.map_err(|e| zerr(e, "SetRawAdvertisingData"))?;
            let status = wait(rx, "OnAdvertisingDataSet").await;
            self.shared.pending.lock().unwrap().adv_data_set.remove(&adv_id);
            match status {
                Ok(0) => {}
                other => {
                    let _ = self.stop_advertising(adv_id).await;
                    return Err(BluezError::InvalidArguments(format!("advertising data refused: {other:?}")));
                }
            }
        }
        Ok(adv_id)
    }

    pub async fn stop_advertising(&self, id: i32) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.shared.pending.lock().unwrap().adv_stopping.insert(id, tx);
        self.proxy().stop_advertising_set(id).await.map_err(|e| zerr(e, "StopAdvertisingSet"))?;
        let _ = tokio::time::timeout(Duration::from_secs(3), rx).await;
        self.shared.pending.lock().unwrap().adv_stopping.remove(&id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_round_trip() {
        let s = GattService {
            uuid: "0000180d-0000-1000-8000-00805f9b34fb".into(),
            handle: 0,
            primary: true,
            characteristics: vec![GattCharacteristic {
                uuid: "00002a37-0000-1000-8000-00805f9b34fb".into(),
                handle: 0,
                properties: 0x10,
                permissions: 0,
                descriptors: vec![GattDescriptor { uuid: crate::gatt::CCCD_UUID.into(), handle: 0, permissions: 0x11 }],
            }],
            includes: vec![],
        };
        // What Floss sends back has the same shape (with handles filled in).
        let out = service_to_floss(&s);
        let v = Value::from(out.into_iter().map(|(k, v)| (k.to_string(), v)).collect::<HashMap<String, Value>>());
        let d: Dict = HashMap::<String, OwnedValue>::try_from(OwnedValue::try_from(v).unwrap()).unwrap();
        assert_eq!(service_from_floss(&d), s);
    }

    /// Floss leaves service instance_ids at 0; they are derived from the
    /// contents, also after a trip over the wire.
    #[test]
    fn remote_service_handles() {
        let ch = |h: u16, descs: Vec<u16>| GattCharacteristic {
            uuid: "00002a05-0000-1000-8000-00805f9b34fb".into(),
            handle: h,
            properties: 0x20,
            permissions: 0,
            descriptors: descs
                .into_iter()
                .map(|d| GattDescriptor { uuid: crate::gatt::CCCD_UUID.into(), handle: d, permissions: 0 })
                .collect(),
        };
        let svc = |uuid: &str, chars| GattService {
            uuid: uuid.into(),
            handle: 0,
            primary: true,
            characteristics: chars,
            includes: vec![],
        };
        let list = [
            svc("00001800-0000-1000-8000-00805f9b34fb", vec![ch(3, vec![]), ch(5, vec![])]),
            svc("00001801-0000-1000-8000-00805f9b34fb", vec![ch(8, vec![9])]),
            svc("0000180f-0000-1000-8000-00805f9b34fb", vec![]),
        ];
        let wire: Vec<HashMap<String, Value>> = list
            .iter()
            .map(|s| service_to_floss(s).into_iter().map(|(k, v)| (k.to_string(), v)).collect())
            .collect();
        let ctxt = zbus::zvariant::serialized::Context::new_dbus(zbus::zvariant::LE, 0);
        let bytes = zbus::zvariant::to_bytes(ctxt, &wire).unwrap();
        let (dicts, _): (Vec<Dict>, _) = bytes.deserialize().unwrap();
        let out = remote_services(&dicts);
        assert_eq!(out.iter().map(|s| s.handle).collect::<Vec<_>>(), vec![1, 6, 10]);
        assert_eq!(out[1].characteristics[0].descriptors[0].handle, 9);
    }
}
