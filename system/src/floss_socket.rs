//! RFCOMM sockets for ProfileManager1 through Floss' SocketManager
//! (`/org/chromium/bluetooth/hciN/adapter`, docs/floss-dbus-api.md §2.6).
//!
//! Floss runs the host stack in user space, so there are no kernel
//! Bluetooth sockets: btadapterd hands out a Unix socket that carries the
//! RFCOMM payload, which is what BlueZ' Profile1.NewConnection passes on.
//!
//! - RegisterCallback(o) -> u, our SocketManagerCallback object.
//! - ListenUsingRfcomm(cb, channel?, uuid?, name?, flags?) and
//!   CreateRfcommSocketToServiceRecord(cb, device, uuid) return a
//!   SocketResult {status, id}; the outcome comes later through the
//!   callback (OnIncomingSocketReady, OnOutgoingConnectionResult). With a
//!   UUID and a name, ListenUsingRfcomm publishes an SDP record; Floss does
//!   the SDP lookup for outgoing connections.
//! - One Accept(cb, id, None) keeps a listener accepting until Close.
//! - `Option<T>` is a dict with the key "optional_value".
//!
//! The same calls as user/src/obex/sockets.rs, which serves OBEX.

use crate::address::Address;
use crate::backend::{Event, Listen, SocketFd};
use crate::error::{BluezError, Result};
use log::{debug, info, warn};
use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::{interface, proxy, Connection};

const CB_ROOT: &str = "/org/bluez/floss_shim";
/// SOCK_FLAG_ENCRYPT | SOCK_FLAG_AUTH.
const SECURE: i32 = 1 | 2;
const SUCCESS: u32 = 0;
const READY_TIMEOUT: Duration = Duration::from_secs(10);
/// Paging, SDP and RFCOMM setup.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(40);

type Dict = HashMap<String, OwnedValue>;

#[proxy(interface = "org.chromium.bluetooth.SocketManager", default_service = "org.chromium.bluetooth")]
trait SocketManager {
    fn register_callback(&self, cb: &ObjectPath<'_>) -> zbus::Result<u32>;
    fn listen_using_rfcomm(
        &self,
        cb: u32,
        channel: HashMap<&str, Value<'_>>,
        uuid: HashMap<&str, Value<'_>>,
        name: HashMap<&str, Value<'_>>,
        flags: HashMap<&str, Value<'_>>,
    ) -> zbus::Result<Dict>;
    fn create_rfcomm_socket_to_service_record(
        &self,
        cb: u32,
        device: HashMap<&str, Value<'_>>,
        uuid: Vec<u8>,
    ) -> zbus::Result<Dict>;
    fn accept(&self, cb: u32, id: u64, timeout_ms: HashMap<&str, Value<'_>>) -> zbus::Result<u32>;
    fn close(&self, cb: u32, id: u64) -> zbus::Result<u32>;
}

fn get<'a, T: TryFrom<&'a Value<'a>>>(d: &'a Dict, key: &str) -> Option<T> {
    d.get(key).and_then(|v| T::try_from(v).ok())
}

fn some<'a>(v: Value<'a>) -> HashMap<&'static str, Value<'a>> {
    HashMap::from([("optional_value", v)])
}

/// "0000110100001000800000805f9b34fb" with dashes -> 16 bytes.
pub fn uuid_bytes(uuid: &str) -> Option<Vec<u8>> {
    let hex: String = uuid.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 {
        return None;
    }
    (0..16).map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()).collect()
}

/// A BluetoothSocket dict: remote address and fd (itself an Option).
fn parse_socket(d: &Dict) -> Option<(Address, OwnedFd)> {
    let addr = d
        .get("remote_device")
        .and_then(|v| Dict::try_from(v.try_clone().ok()?).ok())
        .and_then(|dev| get::<&str>(&dev, "address").and_then(|a| a.parse().ok()))?;
    let fd = match &**d.get("fd")? {
        Value::Dict(inner) => match inner.get::<&str, Value>(&"optional_value").ok()?? {
            Value::Fd(fd) => fd.try_to_owned().ok()?,
            _ => return None,
        },
        Value::Fd(fd) => fd.try_to_owned().ok()?,
        _ => return None,
    };
    Some((addr, OwnedFd::try_from(fd).ok()?))
}

#[derive(Default)]
struct Pending {
    outgoing: HashMap<u64, oneshot::Sender<Option<OwnedFd>>>,
    early: HashMap<u64, Option<OwnedFd>>,
    ready: HashMap<u64, oneshot::Sender<u32>>,
    early_ready: HashMap<u64, u32>,
}

struct Callback {
    hci: i32,
    pending: Arc<Mutex<Pending>>,
    events: mpsc::UnboundedSender<Event>,
}

#[interface(name = "org.chromium.bluetooth.SocketManagerCallback")]
impl Callback {
    fn on_incoming_socket_ready(&self, socket: Dict, status: u32) {
        let id = get::<u64>(&socket, "id").unwrap_or(0);
        debug!("hci{}: listener {id} ready, status {status}", self.hci);
        let mut p = self.pending.lock().unwrap();
        match p.ready.remove(&id) {
            Some(tx) => {
                let _ = tx.send(status);
            }
            None => {
                p.early_ready.insert(id, status);
            }
        }
    }
    fn on_incoming_socket_closed(&self, listener_id: u64, reason: u32) {
        info!("hci{}: listener {listener_id} closed (status {reason})", self.hci);
    }
    fn on_handle_incoming_connection(&self, listener_id: u64, socket: Dict) {
        match parse_socket(&socket) {
            Some((address, fd)) => {
                info!("hci{}: incoming RFCOMM connection from {address} (listener {listener_id})", self.hci);
                let _ = self.events.send(Event::SocketIncoming {
                    hci: self.hci,
                    listener: listener_id,
                    address,
                    fd: SocketFd::new(fd),
                });
            }
            None => warn!("hci{}: incoming connection on listener {listener_id} without fd", self.hci),
        }
    }
    fn on_outgoing_connection_result(&self, connecting_id: u64, result: u32, socket: Dict) {
        let fd = if result == SUCCESS {
            socket
                .get("optional_value")
                .and_then(|v| Dict::try_from(v.try_clone().ok()?).ok())
                .and_then(|d| parse_socket(&d))
                .map(|(_, fd)| fd)
        } else {
            None
        };
        if fd.is_none() {
            info!("hci{}: outgoing connection {connecting_id} failed: status {result}", self.hci);
        }
        let mut p = self.pending.lock().unwrap();
        match p.outgoing.remove(&connecting_id) {
            Some(tx) => {
                let _ = tx.send(fd);
            }
            None => {
                p.early.insert(connecting_id, fd);
            }
        }
    }
}

/// The shim's registration with one btadapterd's SocketManager.
pub struct HciSockets {
    conn: Connection,
    hci: i32,
    mgr: SocketManagerProxy<'static>,
    cb: u32,
    pending: Arc<Mutex<Pending>>,
}

fn cb_path(hci: i32) -> String {
    format!("{CB_ROOT}/hci{hci}/sockets")
}

fn status_of(r: &Dict) -> (u32, u64) {
    (get::<u32>(r, "status").unwrap_or(u32::MAX), get::<u64>(r, "id").unwrap_or(0))
}

impl HciSockets {
    pub async fn new(conn: &Connection, hci: i32, events: mpsc::UnboundedSender<Event>) -> zbus::Result<Arc<Self>> {
        let pending = Arc::new(Mutex::new(Pending::default()));
        let path = cb_path(hci);
        let os = conn.object_server();
        let _ = os.remove::<Callback, _>(path.as_str()).await;
        os.at(path.as_str(), Callback { hci, pending: pending.clone(), events }).await?;
        let mgr = SocketManagerProxy::builder(conn)
            .path(format!("/org/chromium/bluetooth/hci{hci}/adapter"))?
            .build()
            .await?;
        let cb = mgr.register_callback(&ObjectPath::try_from(path.as_str())?).await?;
        Ok(Arc::new(HciSockets { conn: conn.clone(), hci, mgr, cb, pending }))
    }

    pub async fn detach(&self) {
        let _ = self.conn.object_server().remove::<Callback, _>(cb_path(self.hci).as_str()).await;
    }

    pub async fn listen(&self, l: Listen) -> Result<u64> {
        let uuid = uuid_bytes(&l.uuid).ok_or_else(|| BluezError::InvalidArguments(format!("UUID {}", l.uuid)))?;
        let channel = l.channel.map(|c| some(Value::from(c as i32))).unwrap_or_default();
        let flags = some(Value::from(if l.secure { SECURE } else { 0 }));
        let r = self
            .mgr
            .listen_using_rfcomm(self.cb, channel, some(Value::from(uuid)), some(Value::from(l.name.as_str())), flags)
            .await?;
        let (status, id) = status_of(&r);
        if status != SUCCESS {
            return Err(crate::error::from_bt_status(status, "ListenUsingRfcomm"));
        }
        let rx = {
            let mut p = self.pending.lock().unwrap();
            let (tx, rx) = oneshot::channel();
            match p.early_ready.remove(&id) {
                Some(s) => {
                    let _ = tx.send(s);
                }
                None => {
                    p.ready.insert(id, tx);
                }
            }
            rx
        };
        let status = match tokio::time::timeout(READY_TIMEOUT, rx).await {
            Ok(Ok(s)) => s,
            _ => {
                self.pending.lock().unwrap().ready.remove(&id);
                let _ = self.mgr.close(self.cb, id).await;
                return Err(BluezError::Failed("RFCOMM listener did not come up".into()));
            }
        };
        if status != SUCCESS {
            return Err(crate::error::from_bt_status(status, "RFCOMM listener"));
        }
        let status = self.mgr.accept(self.cb, id, HashMap::new()).await?;
        if status != SUCCESS {
            let _ = self.mgr.close(self.cb, id).await;
            return Err(crate::error::from_bt_status(status, "Accept"));
        }
        info!("hci{}: listening for {} ({}) as listener {id}", self.hci, l.name, l.uuid);
        Ok(id)
    }

    pub async fn close(&self, id: u64) -> Result<()> {
        self.mgr.close(self.cb, id).await?;
        Ok(())
    }

    pub async fn connect(&self, addr: Address, uuid: &str) -> Result<OwnedFd> {
        let bytes = uuid_bytes(uuid).ok_or_else(|| BluezError::InvalidArguments(format!("UUID {uuid}")))?;
        let a = addr.to_string();
        let dev = HashMap::from([("address", Value::from(a.as_str())), ("name", Value::from(""))]);
        let r = self.mgr.create_rfcomm_socket_to_service_record(self.cb, dev, bytes).await?;
        let (status, id) = status_of(&r);
        if status != SUCCESS {
            return Err(crate::error::from_bt_status(status, "CreateRfcommSocketToServiceRecord"));
        }
        let rx = {
            let mut p = self.pending.lock().unwrap();
            if let Some(early) = p.early.remove(&id) {
                return early.ok_or_else(|| BluezError::ConnectionAttemptFailed("RFCOMM connection failed".into()));
            }
            let (tx, rx) = oneshot::channel();
            p.outgoing.insert(id, tx);
            rx
        };
        match tokio::time::timeout(CONNECT_TIMEOUT, rx).await {
            Ok(Ok(Some(fd))) => Ok(fd),
            Ok(_) => Err(BluezError::ConnectionAttemptFailed("RFCOMM connection failed".into())),
            Err(_) => {
                self.pending.lock().unwrap().outgoing.remove(&id);
                Err(BluezError::ConnectionAttemptFailed("RFCOMM connection timed out".into()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_to_bytes() {
        assert_eq!(
            uuid_bytes("00001101-0000-1000-8000-00805f9b34fb").unwrap(),
            [0, 0, 0x11, 0x01, 0, 0, 0x10, 0, 0x80, 0, 0, 0x80, 0x5F, 0x9B, 0x34, 0xFB]
        );
        assert!(uuid_bytes("1101").is_none());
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
            ("fd".to_string(), Value::from(HashMap::from([("optional_value", Value::Fd(fd))])).try_into().unwrap()),
        ]);
        let (addr, _fd) = parse_socket(&sock).expect("socket");
        assert_eq!(addr.to_string(), "AA:BB:CC:DD:EE:FF");
    }
}
