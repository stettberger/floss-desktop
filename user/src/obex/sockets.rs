//! RFCOMM and L2CAP sockets through Floss' SocketManager
//! (docs/floss-dbus-api.md §2.6), and the SDP side of Object Push.
//!
//! Floss runs the whole host stack in user space, so there are no kernel
//! Bluetooth sockets: a client asks btadapterd for a connection or a
//! listener and gets a Unix socket carrying the RFCOMM payload. Floss reads
//! the stack's connection header itself; what arrives in the `fd` of a
//! BluetoothSocket is the clean stream.
//!
//! - RegisterCallback(o) -> u, our SocketManagerCallback object.
//! - ListenUsingRfcommWithServiceRecord(cb, name, uuid) and
//!   CreateRfcommSocketToServiceRecord(cb, device, uuid) return a
//!   SocketResult {status, id}; the result comes later through the
//!   callback (OnIncomingSocketReady, OnOutgoingConnectionResult). Floss
//!   does the SDP lookup for outgoing connections.
//! - One Accept(cb, id, None) keeps a listener accepting until Close.
//! - Floss encodes `Option<T>` as a dict with the key "optional_value".
//! - For GOEP 2.0 (OBEX over L2CAP) one SDP record has to name both the
//!   RFCOMM channel and the L2CAP PSM, so the listeners are opened without
//!   records (ListenUsingRfcomm with SOCK_FLAG_NO_SDP, ListenUsingL2capChannel;
//!   channel and PSM arrive in OnIncomingSocketReady) and the record is
//!   made with Bluetooth.CreateSdpRecord (an OppServer record; Floss adds
//!   the GoepL2capPsm attribute when `l2cap_psm` is set). Its handle comes
//!   back in BluetoothCallback.OnSdpRecordCreated. Floss keeps records of
//!   clients that went away, so the caller removes a stale one.
//! - Bluetooth.SdpSearch(device, uuid) answers through
//!   BluetoothCallback.OnSdpSearchComplete; for Object Push the records are
//!   OppServer records with the peer's PSM, if it has one.
//! - Floss' L2CAP sockets use ERTM on BR/EDR and are stream sockets on
//!   Linux; Floss cuts what we write into SDUs of at most the peer's MTU.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::{interface, proxy, Connection};

use super::Res;

const CB_PATH: &str = "/org/floss_desktop_user/sockets";
const BT_CB_PATH: &str = "/org/floss_desktop_user/bluetooth";
/// SOCK_FLAG_ENCRYPT | SOCK_FLAG_AUTH | SOCK_FLAG_NO_SDP.
const SECURE_NO_SDP: i32 = 1 | 2 | 4;
/// BluetoothSocket.sock_type.
const SOCK_L2CAP: u32 = 3;
/// BtSdpType::OppServer.
const SDP_OPP_SERVER: u32 = 5;
const SDP_TIMEOUT: Duration = Duration::from_secs(15);
/// BtStatus::Success.
const SUCCESS: u32 = 0;
/// How long an outgoing RFCOMM connection (paging, SDP, RFCOMM) may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(40);

type Dict = HashMap<String, OwnedValue>;

#[proxy(interface = "org.chromium.bluetooth.SocketManager", default_service = "org.chromium.bluetooth")]
trait SocketManager {
    fn register_callback(&self, cb: &ObjectPath<'_>) -> zbus::Result<u32>;
    fn listen_using_rfcomm_with_service_record(&self, cb: u32, name: &str, uuid: Vec<u8>) -> zbus::Result<Dict>;
    fn listen_using_rfcomm(
        &self,
        cb: u32,
        channel: HashMap<&str, Value<'_>>,
        uuid: HashMap<&str, Value<'_>>,
        name: HashMap<&str, Value<'_>>,
        flags: HashMap<&str, Value<'_>>,
    ) -> zbus::Result<Dict>;
    fn listen_using_l2cap_channel(&self, cb: u32) -> zbus::Result<Dict>;
    fn create_l2cap_channel(&self, cb: u32, device: HashMap<&str, Value<'_>>, psm: i32) -> zbus::Result<Dict>;
    fn create_rfcomm_socket_to_service_record(
        &self,
        cb: u32,
        device: HashMap<&str, Value<'_>>,
        uuid: Vec<u8>,
    ) -> zbus::Result<Dict>;
    fn accept(&self, cb: u32, id: u64, timeout_ms: HashMap<&str, Value<'_>>) -> zbus::Result<u32>;
    fn close(&self, cb: u32, id: u64) -> zbus::Result<u32>;
}

#[proxy(interface = "org.chromium.bluetooth.Bluetooth", default_service = "org.chromium.bluetooth")]
trait Bluetooth {
    fn register_callback(&self, cb: &ObjectPath<'_>) -> zbus::Result<u32>;
    fn create_sdp_record(&self, record: HashMap<&str, Value<'_>>) -> zbus::Result<bool>;
    fn remove_sdp_record(&self, handle: i32) -> zbus::Result<bool>;
    fn sdp_search(&self, device: HashMap<&str, Value<'_>>, uuid: Vec<u8>) -> zbus::Result<bool>;
}

/// An open RFCOMM or L2CAP connection.
pub struct Socket {
    pub fd: OwnedFd,
    /// Upper case, as BlueZ writes it.
    pub addr: String,
    /// RFCOMM channel or L2CAP PSM.
    pub channel: i32,
    pub l2cap: bool,
    /// The listener it came in on (0 for outgoing connections).
    pub listener: u64,
}

impl Socket {
    pub fn into_stream(self) -> std::io::Result<tokio::net::UnixStream> {
        let std = std::os::unix::net::UnixStream::from(self.fd);
        std.set_nonblocking(true)?;
        tokio::net::UnixStream::from_std(std)
    }
}

/// A 128-bit UUID from a 16-bit one on the Bluetooth base UUID.
pub fn uuid16(short: u16) -> Vec<u8> {
    let [hi, lo] = short.to_be_bytes();
    vec![0, 0, hi, lo, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0x80, 0x5F, 0x9B, 0x34, 0xFB]
}

fn get<'a, T: TryFrom<&'a Value<'a>>>(d: &'a Dict, key: &str) -> Option<T> {
    d.get(key).and_then(|v| T::try_from(v).ok())
}

/// A BluetoothSocket dict, or `None` without an fd.
fn parse_socket(d: Dict) -> Option<Socket> {
    let addr = d
        .get("remote_device")
        .and_then(|v| Dict::try_from(v.try_clone().ok()?).ok())
        .and_then(|dev| get::<&str>(&dev, "address").map(str::to_uppercase))
        .unwrap_or_default();
    let channel = get::<i32>(&d, "port").unwrap_or(0);
    let l2cap = get::<u32>(&d, "sock_type") == Some(SOCK_L2CAP);
    // `fd: Option<File>`, so wrapped once more.
    let fd = match &**d.get("fd")? {
        Value::Dict(inner) => match inner.get::<&str, Value>(&"optional_value").ok()?? {
            Value::Fd(fd) => fd.try_to_owned().ok()?,
            _ => return None,
        },
        Value::Fd(fd) => fd.try_to_owned().ok()?,
        _ => return None,
    };
    // Our own copy: the message's fd closes with the message.
    let fd = OwnedFd::try_from(fd).ok()?;
    Some(Socket { fd, addr, channel, l2cap, listener: 0 })
}

/// The number inside one of Floss' `Option<i32>` dicts.
fn optional_i32(d: &Dict, key: &str) -> Option<i32> {
    match &**d.get(key)? {
        Value::Dict(inner) => inner.get::<&str, i32>(&"optional_value").ok()?,
        _ => None,
    }
}

fn some<'a>(v: Value<'a>) -> HashMap<&'static str, Value<'a>> {
    HashMap::from([("optional_value", v)])
}

fn device(addr: &str) -> HashMap<&str, Value<'_>> {
    HashMap::from([("address", Value::from(addr)), ("name", Value::from(""))])
}

/// An OppServer SDP record for Bluetooth.CreateSdpRecord: RFCOMM `channel`
/// and, for GOEP 2.0, L2CAP `psm`; any object format.
pub fn opp_record(name: &str, channel: i32, psm: Option<i32>) -> HashMap<&'static str, Value<'static>> {
    let hdr: HashMap<&str, Value> = HashMap::from([
        ("sdp_type", Value::from(SDP_OPP_SERVER)),
        ("uuid", Value::from(uuid16(super::proto::OPP_UUID16))),
        ("service_name_length", Value::from(name.len() as u32)),
        ("service_name", Value::from(name.to_string())),
        ("rfcomm_channel_number", Value::from(channel)),
        ("l2cap_psm", Value::from(psm.unwrap_or(-1))),
        // OPP 1.2: GOEP 2.0 over L2CAP.
        ("profile_version", Value::from(0x0102i32)),
        ("user1_len", Value::from(0i32)),
        ("user1_data", Value::from(Vec::<u8>::new())),
        ("user2_len", Value::from(0i32)),
        ("user2_data", Value::from(Vec::<u8>::new())),
    ]);
    // Supported Formats List: 0xFF, any type of object; Floss wants 15 bytes.
    let mut formats = vec![0u8; 15];
    formats[0] = 0xFF;
    let ops: HashMap<&str, Value> = HashMap::from([
        ("hdr", Value::from(hdr)),
        ("supported_formats_list_len", Value::from(1i32)),
        ("supported_formats_list", Value::from(formats)),
    ]);
    HashMap::from([("type", Value::from(SDP_OPP_SERVER)), ("0", Value::from(ops))])
}

/// The L2CAP PSM in an OppServer record from an SDP search, if any.
fn record_psm(record: &Dict) -> Option<i32> {
    if get::<u32>(record, "type")? != SDP_OPP_SERVER {
        return None;
    }
    let ops = Dict::try_from(record.get("0")?.try_clone().ok()?).ok()?;
    let hdr = Dict::try_from(ops.get("hdr")?.try_clone().ok()?).ok()?;
    get::<i32>(&hdr, "l2cap_psm").filter(|p| *p > 0)
}

/// Floss' `Option<BluetoothSocket>`.
fn parse_optional(d: Dict) -> Option<Socket> {
    let inner = d.get("optional_value")?.try_clone().ok()?;
    parse_socket(Dict::try_from(inner).ok()?)
}

/// A listener's readiness: status, RFCOMM channel or L2CAP PSM.
type Ready = (u32, Option<i32>);

#[derive(Default)]
struct Pending {
    /// Outgoing connections by socket id.
    outgoing: HashMap<u64, oneshot::Sender<Option<Socket>>>,
    /// Results that came before we knew the id (the call had not returned).
    early: HashMap<u64, Option<Socket>>,
    /// Listeners waiting for OnIncomingSocketReady, and early results.
    ready: HashMap<u64, oneshot::Sender<Ready>>,
    early_ready: HashMap<u64, Ready>,
}

struct Callback {
    pending: Arc<Mutex<Pending>>,
    incoming: mpsc::UnboundedSender<Socket>,
}

#[interface(name = "org.chromium.bluetooth.SocketManagerCallback")]
impl Callback {
    fn on_incoming_socket_ready(&self, socket: Dict, status: u32) {
        let id = get::<u64>(&socket, "id").unwrap_or(0);
        let port = optional_i32(&socket, "channel").or_else(|| optional_i32(&socket, "psm"));
        if status == SUCCESS {
            log::debug!("listener {id} ready on {port:?}");
        } else {
            log::warn!("listener {id} failed: status {status}");
        }
        let mut p = self.pending.lock().unwrap();
        match p.ready.remove(&id) {
            Some(tx) => {
                let _ = tx.send((status, port));
            }
            // Also after an Accept timeout; harmless.
            None => {
                p.early_ready.insert(id, (status, port));
            }
        }
    }
    fn on_incoming_socket_closed(&self, listener_id: u64, reason: u32) {
        log::info!("listener {listener_id} closed (status {reason})");
    }
    fn on_handle_incoming_connection(&self, listener_id: u64, socket: Dict) {
        match parse_socket(socket) {
            Some(mut s) => {
                s.listener = listener_id;
                let kind = if s.l2cap { "L2CAP" } else { "RFCOMM" };
                log::info!("incoming {kind} connection from {} (listener {listener_id})", s.addr);
                let _ = self.incoming.send(s);
            }
            None => log::warn!("incoming connection on listener {listener_id} without fd"),
        }
    }
    fn on_outgoing_connection_result(&self, connecting_id: u64, result: u32, socket: Dict) {
        let dump = format!("{socket:?}");
        let s = if result == SUCCESS { parse_optional(socket) } else { None };
        if result == SUCCESS && s.is_none() {
            log::warn!("outgoing connection {connecting_id}: no usable socket in {dump}");
        }
        if s.is_none() {
            log::info!("outgoing connection {connecting_id} failed: status {result}");
        }
        let mut p = self.pending.lock().unwrap();
        match p.outgoing.remove(&connecting_id) {
            Some(tx) => {
                let _ = tx.send(s);
            }
            None => {
                p.early.insert(connecting_id, s);
            }
        }
    }
}

/// Our registration with one btadapterd.
pub struct Sockets {
    mgr: SocketManagerProxy<'static>,
    cb: u32,
    pending: Arc<Mutex<Pending>>,
}

impl Sockets {
    /// Serves the callback object on `conn` (once per connection) and
    /// registers it with the SocketManager on `hci`. Incoming connections
    /// on any listener go to `incoming`.
    pub async fn register(conn: &Connection, hci: i32, incoming: mpsc::UnboundedSender<Socket>) -> Res<Self> {
        let pending = Arc::new(Mutex::new(Pending::default()));
        // A restarted btadapterd needs a new registration; replace the
        // object so it feeds the new pending table.
        let _ = conn.object_server().remove::<Callback, _>(CB_PATH).await;
        conn.object_server().at(CB_PATH, Callback { pending: pending.clone(), incoming }).await?;
        let mgr = SocketManagerProxy::builder(conn)
            .path(format!("/org/chromium/bluetooth/hci{hci}/adapter"))?
            .build()
            .await?;
        let cb = mgr.register_callback(&ObjectPath::try_from(CB_PATH)?).await?;
        Ok(Sockets { mgr, cb, pending })
    }

    /// Publishes an RFCOMM service with an SDP record and accepts on it
    /// until closed. Returns the listener id.
    pub async fn listen(&self, name: &str, uuid: Vec<u8>) -> Res<u64> {
        let r = self.mgr.listen_using_rfcomm_with_service_record(self.cb, name, uuid).await?;
        let status = get::<u32>(&r, "status").unwrap_or(u32::MAX);
        let id = get::<u64>(&r, "id").unwrap_or(0);
        if status != SUCCESS {
            return Err(format!("ListenUsingRfcommWithServiceRecord: status {status}").into());
        }
        let status = self.mgr.accept(self.cb, id, HashMap::new()).await?;
        if status != SUCCESS {
            return Err(format!("Accept: status {status}").into());
        }
        Ok(id)
    }

    /// Waits for a new listener's channel or PSM, then accepts on it until
    /// closed.
    async fn ready_and_accept(&self, what: &str, r: Dict) -> Res<(u64, i32)> {
        let status = get::<u32>(&r, "status").unwrap_or(u32::MAX);
        let id = get::<u64>(&r, "id").unwrap_or(0);
        if status != SUCCESS {
            return Err(format!("{what}: status {status}").into());
        }
        let rx = {
            let mut p = self.pending.lock().unwrap();
            match p.early_ready.remove(&id) {
                Some(r) => {
                    let (tx, rx) = oneshot::channel();
                    let _ = tx.send(r);
                    rx
                }
                None => {
                    let (tx, rx) = oneshot::channel();
                    p.ready.insert(id, tx);
                    rx
                }
            }
        };
        let (status, port) = match tokio::time::timeout(SDP_TIMEOUT, rx).await {
            Ok(Ok(r)) => r,
            _ => {
                self.pending.lock().unwrap().ready.remove(&id);
                return Err(format!("{what}: no answer").into());
            }
        };
        let port = port.filter(|_| status == SUCCESS).ok_or_else(|| format!("{what}: status {status}"))?;
        let status = self.mgr.accept(self.cb, id, HashMap::new()).await?;
        if status != SUCCESS {
            return Err(format!("Accept: status {status}").into());
        }
        Ok((id, port))
    }

    /// A secure RFCOMM listener without SDP record: (id, channel).
    pub async fn listen_rfcomm_bare(&self) -> Res<(u64, i32)> {
        let r = self
            .mgr
            .listen_using_rfcomm(self.cb, HashMap::new(), HashMap::new(), HashMap::new(), some(Value::from(SECURE_NO_SDP)))
            .await?;
        self.ready_and_accept("ListenUsingRfcomm", r).await
    }

    /// A secure L2CAP (BR/EDR, ERTM) listener on a dynamic PSM: (id, PSM).
    pub async fn listen_l2cap(&self) -> Res<(u64, i32)> {
        let r = self.mgr.listen_using_l2cap_channel(self.cb).await?;
        self.ready_and_accept("ListenUsingL2capChannel", r).await
    }

    pub async fn close(&self, id: u64) {
        let _ = self.mgr.close(self.cb, id).await;
    }

    /// Connects to the service `uuid` on `addr` over RFCOMM.
    pub async fn connect(&self, addr: &str, uuid: Vec<u8>) -> Res<Socket> {
        let r = self.mgr.create_rfcomm_socket_to_service_record(self.cb, device(addr), uuid).await?;
        self.outgoing("CreateRfcommSocketToServiceRecord", r).await
    }

    /// Connects to `psm` on `addr` over L2CAP (secure, ERTM).
    pub async fn connect_l2cap(&self, addr: &str, psm: i32) -> Res<Socket> {
        let r = self.mgr.create_l2cap_channel(self.cb, device(addr), psm).await?;
        self.outgoing("CreateL2capChannel", r).await
    }

    async fn outgoing(&self, what: &str, r: Dict) -> Res<Socket> {
        let status = get::<u32>(&r, "status").unwrap_or(u32::MAX);
        let id = get::<u64>(&r, "id").unwrap_or(0);
        if status != SUCCESS {
            return Err(format!("{what}: status {status}").into());
        }
        let rx = {
            let mut p = self.pending.lock().unwrap();
            if let Some(early) = p.early.remove(&id) {
                return early.ok_or_else(|| "connection failed".into());
            }
            let (tx, rx) = oneshot::channel();
            p.outgoing.insert(id, tx);
            rx
        };
        match tokio::time::timeout(CONNECT_TIMEOUT, rx).await {
            Ok(Ok(Some(s))) => Ok(s),
            Ok(_) => Err("connection failed".into()),
            Err(_) => {
                self.pending.lock().unwrap().outgoing.remove(&id);
                Err("connection timed out".into())
            }
        }
    }
}

#[derive(Default)]
struct SdpPending {
    /// Waiting for OnSdpRecordCreated of our record, by its PSM.
    created: Option<(i32, oneshot::Sender<i32>)>,
    /// SDP searches by address.
    searches: HashMap<String, oneshot::Sender<Vec<Dict>>>,
}

struct BtCallback {
    pending: Arc<Mutex<SdpPending>>,
}

/// Only the SDP methods; Floss' calls of the other BluetoothCallback
/// methods get an UnknownMethod error, which it ignores.
#[interface(name = "org.chromium.bluetooth.BluetoothCallback")]
impl BtCallback {
    fn on_sdp_record_created(&self, record: Dict, handle: i32) {
        let psm = record_psm(&record);
        let mut p = self.pending.lock().unwrap();
        if let Some((want, _)) = &p.created {
            if psm == Some(*want) {
                let (_, tx) = p.created.take().unwrap();
                let _ = tx.send(handle);
            }
        }
    }
    fn on_sdp_search_complete(&self, device: Dict, _uuid: Vec<u8>, records: Vec<Dict>) {
        let addr = get::<&str>(&device, "address").unwrap_or("").to_uppercase();
        if let Some(tx) = self.pending.lock().unwrap().searches.remove(&addr) {
            let _ = tx.send(records);
        }
    }
}

/// SDP through Floss' Bluetooth interface: our OPP record, peers' PSMs.
pub struct Sdp {
    bt: BluetoothProxy<'static>,
    pending: Arc<Mutex<SdpPending>>,
}

impl Sdp {
    pub async fn register(conn: &Connection, hci: i32) -> Res<Self> {
        let pending = Arc::new(Mutex::new(SdpPending::default()));
        let _ = conn.object_server().remove::<BtCallback, _>(BT_CB_PATH).await;
        conn.object_server().at(BT_CB_PATH, BtCallback { pending: pending.clone() }).await?;
        let bt = BluetoothProxy::builder(conn)
            .path(format!("/org/chromium/bluetooth/hci{hci}/adapter"))?
            .build()
            .await?;
        bt.register_callback(&ObjectPath::try_from(BT_CB_PATH)?).await?;
        Ok(Sdp { bt, pending })
    }

    /// Publishes the Object Push record; returns its handle, or `None` if
    /// the record exists but its handle never reached us (no callbacks:
    /// the system bus policy lacks BluetoothCallback).
    pub async fn create_opp_record(&self, name: &str, channel: i32, psm: i32) -> Res<Option<i32>> {
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().created = Some((psm, tx));
        if !self.bt.create_sdp_record(opp_record(name, channel, Some(psm))).await? {
            return Err("CreateSdpRecord refused".into());
        }
        match tokio::time::timeout(SDP_TIMEOUT, rx).await {
            Ok(Ok(h)) => Ok(Some(h)),
            _ => Ok(None),
        }
    }

    pub async fn remove_record(&self, handle: i32) -> bool {
        self.bt.remove_sdp_record(handle).await.unwrap_or(false)
    }

    /// The L2CAP PSM of `addr`'s Object Push service, if it offers GOEP 2.0.
    pub async fn opp_psm(&self, addr: &str) -> Option<i32> {
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().searches.insert(addr.to_uppercase(), tx);
        if !self.bt.sdp_search(device(addr), uuid16(super::proto::OPP_UUID16)).await.unwrap_or(false) {
            self.pending.lock().unwrap().searches.remove(&addr.to_uppercase());
            return None;
        }
        match tokio::time::timeout(SDP_TIMEOUT, rx).await {
            Ok(Ok(records)) => records.iter().find_map(record_psm),
            _ => {
                self.pending.lock().unwrap().searches.remove(&addr.to_uppercase());
                log::info!("{addr}: no SDP answer");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opp_uuid() {
        assert_eq!(
            uuid16(0x1105),
            [0, 0, 0x11, 0x05, 0, 0, 0x10, 0, 0x80, 0, 0, 0x80, 0x5F, 0x9B, 0x34, 0xFB]
        );
    }

    #[test]
    fn socket_from_floss_dict() {
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        let fd = zbus::zvariant::Fd::from(OwnedFd::from(a));
        let dev: Dict = HashMap::from([
            ("address".to_string(), OwnedValue::from(zbus::zvariant::Str::from("aa:bb:cc:dd:ee:ff"))),
            ("name".to_string(), OwnedValue::from(zbus::zvariant::Str::from("Pixel"))),
        ]);
        let sock: Dict = HashMap::from([
            ("id".to_string(), OwnedValue::from(7u64)),
            ("remote_device".to_string(), Value::from(dev).try_into().unwrap()),
            ("port".to_string(), OwnedValue::from(12i32)),
            // What btadapterd sends: `fd` is an Option, too.
            ("fd".to_string(), Value::from(HashMap::from([("optional_value", Value::Fd(fd))])).try_into().unwrap()),
        ]);
        let wrapped: Dict = HashMap::from([("optional_value".to_string(), Value::from(sock).try_into().unwrap())]);
        let s = parse_optional(wrapped).expect("socket");
        assert_eq!(s.addr, "AA:BB:CC:DD:EE:FF");
        assert_eq!(s.channel, 12);
        assert!(parse_optional(HashMap::new()).is_none());
    }

    /// Our record, sent through D-Bus marshalling, reads back with its PSM
    /// (the same shape an SDP search delivers).
    #[test]
    fn opp_record_roundtrip() {
        let rec = Value::from(opp_record("OBEX Object Push", 12, Some(0x1005)));
        assert_eq!(rec.value_signature().to_string(), "a{sv}");
        let d: Dict = rec.try_into().unwrap();
        assert_eq!(record_psm(&d), Some(0x1005));
        let none: Dict = Value::from(opp_record("x", 12, None)).try_into().unwrap();
        assert_eq!(record_psm(&none), None);
    }

    #[test]
    fn optional_values() {
        let d: Dict = HashMap::from([(
            "psm".to_string(),
            Value::from(HashMap::from([("optional_value", Value::from(4101i32))])).try_into().unwrap(),
        )]);
        assert_eq!(optional_i32(&d, "psm"), Some(4101));
        assert_eq!(optional_i32(&d, "channel"), None);
    }
}
