//! RFCOMM sockets through Floss' SocketManager (docs/floss-dbus-api.md §2.6).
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

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::{interface, proxy, Connection};

use super::Res;

const CB_PATH: &str = "/org/floss_pipewire/sockets";
/// BtStatus::Success.
const SUCCESS: u32 = 0;
/// How long an outgoing RFCOMM connection (paging, SDP, RFCOMM) may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(40);

type Dict = HashMap<String, OwnedValue>;

#[proxy(interface = "org.chromium.bluetooth.SocketManager", default_service = "org.chromium.bluetooth")]
trait SocketManager {
    fn register_callback(&self, cb: &ObjectPath<'_>) -> zbus::Result<u32>;
    fn listen_using_rfcomm_with_service_record(&self, cb: u32, name: &str, uuid: Vec<u8>) -> zbus::Result<Dict>;
    fn create_rfcomm_socket_to_service_record(
        &self,
        cb: u32,
        device: HashMap<&str, Value<'_>>,
        uuid: Vec<u8>,
    ) -> zbus::Result<Dict>;
    fn accept(&self, cb: u32, id: u64, timeout_ms: HashMap<&str, Value<'_>>) -> zbus::Result<u32>;
    fn close(&self, cb: u32, id: u64) -> zbus::Result<u32>;
}

/// An open RFCOMM connection.
pub struct Socket {
    pub fd: OwnedFd,
    /// Upper case, as BlueZ writes it.
    pub addr: String,
    pub channel: i32,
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
    Some(Socket { fd, addr, channel })
}

/// Floss' `Option<BluetoothSocket>`.
fn parse_optional(d: Dict) -> Option<Socket> {
    let inner = d.get("optional_value")?.try_clone().ok()?;
    parse_socket(Dict::try_from(inner).ok()?)
}

#[derive(Default)]
struct Pending {
    /// Outgoing connections by socket id.
    outgoing: HashMap<u64, oneshot::Sender<Option<Socket>>>,
    /// Results that came before we knew the id (the call had not returned).
    early: HashMap<u64, Option<Socket>>,
}

struct Callback {
    pending: Arc<Mutex<Pending>>,
    incoming: mpsc::UnboundedSender<Socket>,
}

#[interface(name = "org.chromium.bluetooth.SocketManagerCallback")]
impl Callback {
    fn on_incoming_socket_ready(&self, socket: Dict, status: u32) {
        let id = get::<u64>(&socket, "id").unwrap_or(0);
        if status == SUCCESS {
            log::debug!("listener {id} ready");
        } else {
            log::warn!("listener {id} failed: status {status}");
        }
    }
    fn on_incoming_socket_closed(&self, listener_id: u64, reason: u32) {
        log::info!("listener {listener_id} closed (status {reason})");
    }
    fn on_handle_incoming_connection(&self, listener_id: u64, socket: Dict) {
        match parse_socket(socket) {
            Some(s) => {
                log::info!("incoming RFCOMM connection from {} (listener {listener_id})", s.addr);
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

    /// Connects to the service `uuid` on `addr`.
    pub async fn connect(&self, addr: &str, uuid: Vec<u8>) -> Res<Socket> {
        let device = HashMap::from([("address", Value::from(addr)), ("name", Value::from(""))]);
        let r = self.mgr.create_rfcomm_socket_to_service_record(self.cb, device, uuid).await?;
        let status = get::<u32>(&r, "status").unwrap_or(u32::MAX);
        let id = get::<u64>(&r, "id").unwrap_or(0);
        if status != SUCCESS {
            return Err(format!("CreateRfcommSocketToServiceRecord: status {status}").into());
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
}
