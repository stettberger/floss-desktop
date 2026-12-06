//! GATT client objects: `org.bluez.GattService1`, `GattCharacteristic1` and
//! `GattDescriptor1` below a device, with BlueZ' layout:
//!
//! ```text
//! /org/bluez/hciN/dev_XX_…/serviceSSSS               start handle
//! /org/bluez/hciN/dev_XX_…/serviceSSSS/charCCCC      declaration handle
//! /org/bluez/hciN/dev_XX_…/serviceSSSS/charCCCC/descDDDD
//! ```
//!
//! Floss names a characteristic by its value handle; the declaration comes
//! right before it (Core Vol 3 Part G 3.3), so `CCCC` is value handle - 1.
//!
//! Floss has a client-id API: the backend registers one GATT client per
//! adapter and turns its callbacks into [`Event`]s. Our client connects
//! when a BlueZ client calls Device1.Connect on an LE device, and attaches
//! to every other LE link without holding it (opportunistic), so services
//! show up for paired keyboards as with bluetoothd.

use crate::address::{device_path, Address};
use crate::backend::{DeviceType, Event, GattCharacteristic, GattDescriptor, GattService, WriteKind};
use crate::error::{BluezError, Result};
use crate::tree::{sender, Ctx, Device};
use log::{debug, info, warn};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::unix::AsyncFd;
use tokio::sync::oneshot;
use zbus::message::Header;
use zbus::names::OwnedUniqueName;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, Value};
use zbus::{interface, Connection};

pub const CCCD_UUID: &str = "00002902-0000-1000-8000-00805f9b34fb";
const GATT_CONNECT_TIMEOUT: Duration = Duration::from_secs(45);
/// How long Device1.Connect waits for Floss to report the ACL after GATT.
const ACL_WAIT: Duration = Duration::from_secs(5);

/// Characteristic properties (Core Vol 3 Part G 3.3.1.1).
pub mod prop {
    pub const BROADCAST: u8 = 0x01;
    pub const READ: u8 = 0x02;
    pub const WRITE_WITHOUT_RESPONSE: u8 = 0x04;
    pub const WRITE: u8 = 0x08;
    pub const NOTIFY: u8 = 0x10;
    pub const INDICATE: u8 = 0x20;
    pub const SIGNED_WRITE: u8 = 0x40;
    pub const EXTENDED: u8 = 0x80;
}

/// BlueZ' Flags for a remote characteristic.
pub fn char_flags(p: u8) -> Vec<String> {
    let names = [
        (prop::BROADCAST, "broadcast"),
        (prop::READ, "read"),
        (prop::WRITE_WITHOUT_RESPONSE, "write-without-response"),
        (prop::WRITE, "write"),
        (prop::NOTIFY, "notify"),
        (prop::INDICATE, "indicate"),
        (prop::SIGNED_WRITE, "authenticated-signed-writes"),
        (prop::EXTENDED, "extended-properties"),
    ];
    names.iter().filter(|(bit, _)| p & bit != 0).map(|(_, n)| n.to_string()).collect()
}

/// What we know about one remote device's GATT database.
#[derive(Default)]
pub struct RemoteDb {
    pub services: Vec<GattService>,
    /// Discovery finished (BlueZ' ServicesResolved).
    pub resolved: bool,
    /// Our client's link is up.
    pub connected: bool,
    /// We asked Floss to close our client (Device1.Disconnect).
    pub closing: bool,
    /// We opened the link (Device1.Connect), so Disconnect must close it.
    pub direct: bool,
    pub mtu: u16,
    /// Last value read or notified, by value/descriptor handle.
    pub values: HashMap<u16, Vec<u8>>,
    /// D-Bus clients that called StartNotify, by value handle.
    pub notify: BTreeMap<u16, BTreeSet<OwnedUniqueName>>,
    /// Characteristics whose writes go through an AcquireWrite socket.
    pub write_acquired: BTreeSet<u16>,
    /// AcquireNotify: its client and our end of the socket, by value handle.
    pub notify_acquired: HashMap<u16, (OwnedUniqueName, Arc<AsyncFd<OwnedFd>>)>,
    /// Paths exported for this device, parents first.
    pub exported: Vec<String>,
}

impl RemoteDb {
    fn characteristic(&self, handle: u16) -> Option<(&GattService, &GattCharacteristic)> {
        self.services
            .iter()
            .find_map(|s| s.characteristics.iter().find(|c| c.handle == handle).map(|c| (s, c)))
    }

    fn descriptor(&self, handle: u16) -> Option<(&GattService, &GattCharacteristic, &GattDescriptor)> {
        self.services.iter().find_map(|s| {
            s.characteristics
                .iter()
                .find_map(|c| c.descriptors.iter().find(|d| d.handle == handle).map(|d| (s, c, d)))
        })
    }
}

#[derive(Default)]
pub struct ClientState {
    pub remote: BTreeMap<(i32, Address), RemoteDb>,
    /// Callers of Device1.Connect on an LE device, waiting for our GATT link.
    pending: HashMap<(i32, Address), Vec<oneshot::Sender<u32>>>,
}

pub fn service_path(hci: i32, addr: &Address, handle: u16) -> String {
    format!("{}/service{handle:04x}", device_path(hci, addr))
}

pub fn char_path(hci: i32, addr: &Address, service: u16, value_handle: u16) -> String {
    format!("{}/char{:04x}", service_path(hci, addr, service), value_handle.saturating_sub(1))
}

pub fn desc_path(hci: i32, addr: &Address, service: u16, value_handle: u16, handle: u16) -> String {
    format!("{}/desc{handle:04x}", char_path(hci, addr, service, value_handle))
}

fn path(p: String) -> OwnedObjectPath {
    ObjectPath::try_from(p).expect("valid path").into()
}

/// Whether BlueZ would talk GATT over LE to this device rather than connect
/// BR/EDR profiles.
pub fn is_le(device_type: DeviceType, class: Option<u32>) -> bool {
    match device_type {
        DeviceType::Le => true,
        DeviceType::Unknown => class.is_none(),
        DeviceType::Bredr | DeviceType::Dual => false,
    }
}

/// ServicesResolved: our GATT discovery is done, or (BR/EDR, where Floss
/// resolves services itself) the link is up.
pub async fn services_resolved(ctx: &Ctx, hci: i32, addr: Address, connected: bool, le: bool) -> bool {
    let st = ctx.state.lock().await;
    match st.gatt.remote.get(&(hci, addr)) {
        Some(db) => db.resolved,
        None => connected && !le,
    }
}

// ---------------------------------------------------------------------------
// Device1.Connect / Disconnect for LE devices

/// Opens our GATT link and returns once it is up, like bluetoothd's
/// Device1.Connect on an LE device. Services follow (ServicesResolved).
pub async fn connect(ctx: &Ctx, hci: i32, addr: Address) -> Result<()> {
    let rx = {
        let mut st = ctx.state.lock().await;
        let db = st.gatt.remote.entry((hci, addr)).or_default();
        if db.connected && db.direct {
            return Ok(());
        }
        db.direct = true;
        let (tx, rx) = oneshot::channel();
        st.gatt.pending.entry((hci, addr)).or_default().push(tx);
        rx
    };
    if let Err(e) = ctx.backend.gatt_connect(hci, addr, true).await {
        ctx.state.lock().await.gatt.pending.remove(&(hci, addr));
        return Err(e);
    }
    match tokio::time::timeout(GATT_CONNECT_TIMEOUT, rx).await {
        Ok(Ok(0)) => {
            // bluetoothd answers once Connected is true; clients (bleak)
            // check it right after. Floss reports the ACL a little later
            // than the GATT connection.
            let until = tokio::time::Instant::now() + ACL_WAIT;
            while tokio::time::Instant::now() < until {
                if ctx.state.lock().await.devices.get(&(hci, addr)).is_some_and(|d| d.connected) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Ok(())
        }
        Ok(Ok(s)) => Err(BluezError::Failed(format!("le-connection-abort-by-local (GATT status {s:#x})"))),
        Ok(Err(_)) | Err(_) => {
            ctx.state.lock().await.gatt.pending.remove(&(hci, addr));
            let _ = ctx.backend.gatt_disconnect(hci, addr).await;
            Err(BluezError::Failed("le-connection-abort-by-local (timeout)".into()))
        }
    }
}

/// Closes our GATT link, if we hold one. Returns whether there was one.
pub async fn disconnect(ctx: &Ctx, hci: i32, addr: Address) -> bool {
    let ours = ctx.state.lock().await.gatt.remote.get(&(hci, addr)).is_some_and(|d| d.connected || d.direct);
    if ours {
        if let Some(db) = ctx.state.lock().await.gatt.remote.get_mut(&(hci, addr)) {
            db.closing = true;
        }
        if let Err(e) = ctx.backend.gatt_disconnect(hci, addr).await {
            debug!("{addr}: GATT disconnect: {e:?}");
        }
        if let Some(db) = ctx.state.lock().await.gatt.remote.get_mut(&(hci, addr)) {
            db.direct = false;
        }
    }
    ours
}

/// A device's link changed (Device1.Connected). Attaches our client to new
/// LE links; on loss, drops the objects as bluetoothd does.
pub async fn link_changed(ctx: &Ctx, hci: i32, addr: Address, connected: bool, le: bool) {
    if connected {
        let known = ctx.state.lock().await.gatt.remote.contains_key(&(hci, addr));
        if le && !known {
            ctx.state.lock().await.gatt.remote.entry((hci, addr)).or_default();
            debug!("{addr}: attaching GATT client to the new LE link");
            if let Err(e) = ctx.backend.gatt_connect(hci, addr, false).await {
                warn!("{addr}: GATT attach: {e:?}");
            }
        }
    } else {
        drop_device(ctx, hci, addr).await;
    }
}

/// Removes everything GATT of a device (link gone or device removed).
pub async fn drop_device(ctx: &Ctx, hci: i32, addr: Address) {
    let db = ctx.state.lock().await.gatt.remote.remove(&(hci, addr));
    if let Some(db) = db {
        unexport(&ctx.conn, &db.exported).await;
        if db.resolved {
            emit_services_resolved(ctx, hci, addr).await;
        }
    }
    for tx in ctx.state.lock().await.gatt.pending.remove(&(hci, addr)).unwrap_or_default() {
        let _ = tx.send(0x85); // GATT_ERROR, like a dropped link
    }
}

async fn unexport(conn: &Connection, paths: &[String]) {
    let os = conn.object_server();
    // Children first, so InterfacesRemoved comes in a sensible order.
    for p in paths.iter().rev() {
        let _ = os.remove::<DescriptorObj, _>(p.as_str()).await;
        let _ = os.remove::<CharacteristicObj, _>(p.as_str()).await;
        let _ = os.remove::<ServiceObj, _>(p.as_str()).await;
    }
}

async fn emit_services_resolved(ctx: &Ctx, hci: i32, addr: Address) {
    if let Ok(iface) = ctx.conn.object_server().interface::<_, Device>(device_path(hci, &addr)).await {
        let _ = iface.get().await.services_resolved_changed(iface.signal_emitter()).await;
    }
}

// ---------------------------------------------------------------------------
// Events from the backend

pub async fn handle_event(ctx: &Ctx, ev: Event) -> zbus::Result<()> {
    match ev {
        Event::GattConnection { hci, address, connected, status } => {
            let waiters = {
                let mut st = ctx.state.lock().await;
                let ws = st.gatt.pending.remove(&(hci, address)).unwrap_or_default();
                if connected && status == 0 {
                    st.gatt.remote.entry((hci, address)).or_default().connected = true;
                }
                ws
            };
            for tx in waiters {
                let _ = tx.send(if connected { status } else { status.max(1) });
            }
            if !connected {
                let closing = ctx.state.lock().await.gatt.remote.get(&(hci, address)).is_some_and(|d| d.closing);
                drop_device(ctx, hci, address).await;
                // Floss sometimes closes our client right after it opened
                // while the link stays up; attach again then.
                let le_up = ctx
                    .state
                    .lock()
                    .await
                    .devices
                    .get(&(hci, address))
                    .is_some_and(|d| d.connected && is_le(d.device_type, d.class));
                if le_up && !closing {
                    let ctx = ctx.clone();
                    tokio::spawn(async move { link_changed(&ctx, hci, address, true, true).await });
                }
            }
        }
        Event::GattServices { hci, address, services } => export_services(ctx, hci, address, services).await?,
        Event::GattNotification { hci, address, handle, value } => {
            let svc = {
                let mut st = ctx.state.lock().await;
                let Some(db) = st.gatt.remote.get_mut(&(hci, address)) else { return Ok(()) };
                if let Some((_, fd)) = db.notify_acquired.get(&handle) {
                    // A full socket drops the value, as in bluetoothd.
                    if let Err(e) = send_packet(fd.get_ref(), &value) {
                        debug!("{address}: AcquireNotify socket of {handle:#x}: {e}");
                    }
                }
                db.values.insert(handle, value);
                db.characteristic(handle).map(|(s, _)| s.handle)
            };
            if let Some(svc) = svc {
                let p = char_path(hci, &address, svc, handle);
                if let Ok(iface) = ctx.conn.object_server().interface::<_, CharacteristicObj>(p.as_str()).await {
                    iface.get().await.value_changed(iface.signal_emitter()).await?;
                }
            }
        }
        Event::GattMtu { hci, address, mtu } => {
            if let Some(db) = ctx.state.lock().await.gatt.remote.get_mut(&(hci, address)) {
                db.mtu = mtu;
            }
        }
        _ => {}
    }
    Ok(())
}

async fn export_services(ctx: &Ctx, hci: i32, addr: Address, services: Vec<GattService>) -> zbus::Result<()> {
    info!("{addr}: {} GATT services", services.len());
    let old = {
        let mut st = ctx.state.lock().await;
        // The device may be gone already; then there is nothing to show.
        if !st.devices.contains_key(&(hci, addr)) {
            return Ok(());
        }
        let db = st.gatt.remote.entry((hci, addr)).or_default();
        db.connected = true;
        db.services = services.clone();
        db.values.clear();
        db.notify.clear();
        std::mem::take(&mut db.exported)
    };
    unexport(&ctx.conn, &old).await;

    let os = ctx.conn.object_server();
    let mut exported = vec![];
    for s in &services {
        let sp = service_path(hci, &addr, s.handle);
        os.at(sp.as_str(), ServiceObj { ctx: ctx.clone(), hci, addr, handle: s.handle }).await?;
        exported.push(sp);
        for c in &s.characteristics {
            let cp = char_path(hci, &addr, s.handle, c.handle);
            os.at(cp.as_str(), CharacteristicObj { ctx: ctx.clone(), hci, addr, handle: c.handle }).await?;
            exported.push(cp);
            for d in &c.descriptors {
                let dp = desc_path(hci, &addr, s.handle, c.handle, d.handle);
                os.at(dp.as_str(), DescriptorObj { ctx: ctx.clone(), hci, addr, handle: d.handle }).await?;
                exported.push(dp);
            }
        }
    }
    let changed = {
        let mut st = ctx.state.lock().await;
        let db = st.gatt.remote.entry((hci, addr)).or_default();
        db.exported = exported;
        !std::mem::replace(&mut db.resolved, true)
    };
    if changed {
        emit_services_resolved(ctx, hci, addr).await;
    }
    Ok(())
}

/// Paths and interface kinds of all exported GATT objects, for
/// GetManagedObjects.
pub async fn exported(ctx: &Ctx) -> Vec<String> {
    let st = ctx.state.lock().await;
    st.gatt.remote.values().flat_map(|d| d.exported.iter().cloned()).collect()
}

/// A D-Bus client left: end its notification sessions.
pub async fn client_gone(ctx: &Ctx, name: &OwnedUniqueName) {
    let todo: Vec<(i32, Address, u16)> = {
        let st = ctx.state.lock().await;
        st.gatt
            .remote
            .iter()
            .flat_map(|(k, db)| {
                db.notify.iter().filter(|(_, c)| c.contains(name)).map(move |(h, _)| (k.0, k.1, *h))
            })
            .collect()
    };
    for (hci, addr, handle) in todo {
        let _ = stop_notify(ctx, hci, addr, handle, name).await;
    }
}

// ---------------------------------------------------------------------------
// Notifications

fn cccd_of(c: &GattCharacteristic) -> Option<u16> {
    c.descriptors.iter().find(|d| d.uuid == CCCD_UUID).map(|d| d.handle)
}

async fn start_notify(ctx: &Ctx, hci: i32, addr: Address, handle: u16, client: OwnedUniqueName) -> Result<()> {
    let (first, props, cccd, svc) = {
        let mut st = ctx.state.lock().await;
        let db = st.gatt.remote.get_mut(&(hci, addr)).ok_or_else(not_connected)?;
        let (s, c) = db.characteristic(handle).ok_or_else(not_found)?;
        let (props, cccd, svc) = (c.properties, cccd_of(c), s.handle);
        if props & (prop::NOTIFY | prop::INDICATE) == 0 {
            return Err(BluezError::NotSupported("Notify not supported".into()));
        }
        let clients = db.notify.entry(handle).or_default();
        if clients.contains(&client) {
            return Err(BluezError::InProgress("Already notifying".into()));
        }
        let first = clients.is_empty();
        clients.insert(client.clone());
        (first, props, cccd, svc)
    };
    if !first {
        return Ok(());
    }
    let result = async {
        ctx.backend.gatt_register_notify(hci, addr, handle, true).await?;
        if let Some(cccd) = cccd {
            // Notifications if offered, else indications (as bluetoothd).
            let v: u16 = if props & prop::NOTIFY != 0 { 1 } else { 2 };
            ctx.backend.gatt_write_descriptor(hci, addr, cccd, v.to_le_bytes().to_vec()).await?;
        }
        Ok(())
    }
    .await;
    if let Err(e) = result {
        if let Some(db) = ctx.state.lock().await.gatt.remote.get_mut(&(hci, addr)) {
            if let Some(c) = db.notify.get_mut(&handle) {
                c.remove(&client);
            }
        }
        let _ = ctx.backend.gatt_register_notify(hci, addr, handle, false).await;
        return Err(e);
    }
    emit_notifying(ctx, hci, addr, svc, handle).await;
    Ok(())
}

async fn stop_notify(ctx: &Ctx, hci: i32, addr: Address, handle: u16, client: &OwnedUniqueName) -> Result<()> {
    let (last, cccd, svc) = {
        let mut st = ctx.state.lock().await;
        let db = st.gatt.remote.get_mut(&(hci, addr)).ok_or_else(not_connected)?;
        let (s, c) = db.characteristic(handle).ok_or_else(not_found)?;
        let (cccd, svc) = (cccd_of(c), s.handle);
        let clients = db.notify.entry(handle).or_default();
        if !clients.remove(client) {
            return Err(BluezError::Failed("No notify session started".into()));
        }
        (clients.is_empty(), cccd, svc)
    };
    if last {
        if let Some(cccd) = cccd {
            if let Err(e) = ctx.backend.gatt_write_descriptor(hci, addr, cccd, vec![0, 0]).await {
                debug!("{addr}: clearing CCCD {cccd:#x}: {e:?}");
            }
        }
        let _ = ctx.backend.gatt_register_notify(hci, addr, handle, false).await;
        emit_notifying(ctx, hci, addr, svc, handle).await;
    }
    Ok(())
}

async fn emit_notifying(ctx: &Ctx, hci: i32, addr: Address, svc: u16, handle: u16) {
    let p = char_path(hci, &addr, svc, handle);
    if let Ok(iface) = ctx.conn.object_server().interface::<_, CharacteristicObj>(p.as_str()).await {
        let _ = iface.get().await.notifying_changed(iface.signal_emitter()).await;
    }
}

// ---------------------------------------------------------------------------
// AcquireWrite and AcquireNotify: as bluetoothd, a SOCK_SEQPACKET socket per
// characteristic. Each packet the client writes is one Write Without
// Response; each notification is one packet. Closing the socket ends it.

fn seqpacket_pair() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: socketpair fills both fds on success; we own them afterwards.
    let r = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) };
    if r < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let (ours, theirs) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    // SAFETY: plain fcntl on an fd we own.
    unsafe {
        let fl = libc::fcntl(ours.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(ours.as_raw_fd(), libc::F_SETFL, fl | libc::O_NONBLOCK);
    }
    Ok((ours, theirs))
}

fn async_fd(fd: OwnedFd) -> Result<AsyncFd<OwnedFd>> {
    // SAFETY: an OwnedFd stays open and the same fd while the AsyncFd owns it.
    unsafe { AsyncFd::register(fd) }.map_err(|e| BluezError::Failed(format!("{e}")))
}

fn send_packet(fd: &OwnedFd, data: &[u8]) -> std::io::Result<()> {
    // SAFETY: data is a valid buffer of its length.
    let n = unsafe {
        libc::send(fd.as_raw_fd(), data.as_ptr().cast(), data.len(), libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL)
    };
    if n < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
}

/// One packet, or None once the other end closed.
async fn recv_packet(fd: &AsyncFd<OwnedFd>, buf: &mut [u8]) -> Option<usize> {
    loop {
        let mut guard = fd.readable().await.ok()?;
        // SAFETY: buf is a valid, writable buffer of its length.
        let r = guard.try_io(|inner| {
            let n = unsafe { libc::recv(inner.get_ref().as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n < 0 { Err(std::io::Error::last_os_error()) } else { Ok(n as usize) }
        });
        match r {
            Ok(Ok(0)) | Ok(Err(_)) => return None,
            Ok(Ok(n)) => return Some(n),
            Err(_would_block) => continue,
        }
    }
}

/// The ATT MTU of the link, at least the default 23.
async fn link_mtu(ctx: &Ctx, hci: i32, addr: Address) -> u16 {
    let st = ctx.state.lock().await;
    st.gatt.remote.get(&(hci, addr)).map(|d| d.mtu).filter(|m| *m != 0).unwrap_or(23)
}

async fn emit_acquired(ctx: &Ctx, hci: i32, addr: Address, handle: u16, write: bool) {
    let svc = {
        let st = ctx.state.lock().await;
        st.gatt.remote.get(&(hci, addr)).and_then(|d| d.characteristic(handle).map(|(s, _)| s.handle))
    };
    let Some(svc) = svc else { return };
    let p = char_path(hci, &addr, svc, handle);
    if let Ok(iface) = ctx.conn.object_server().interface::<_, CharacteristicObj>(p.as_str()).await {
        let o = iface.get().await;
        let _ = if write {
            o.write_acquired_changed(iface.signal_emitter()).await
        } else {
            o.notify_acquired_changed(iface.signal_emitter()).await
        };
    }
}

async fn acquire_write(ctx: &Ctx, hci: i32, addr: Address, handle: u16) -> Result<(OwnedFd, u16)> {
    {
        let mut st = ctx.state.lock().await;
        let db = st.gatt.remote.get_mut(&(hci, addr)).ok_or_else(not_connected)?;
        let (_, c) = db.characteristic(handle).ok_or_else(not_found)?;
        if c.properties & prop::WRITE_WITHOUT_RESPONSE == 0 {
            return Err(BluezError::NotSupported("Write without response not supported".into()));
        }
        if !db.write_acquired.insert(handle) {
            return Err(BluezError::NotPermitted("Write acquired".into()));
        }
    }
    let (ours, theirs) = match seqpacket_pair() {
        Ok(p) => p,
        Err(e) => {
            if let Some(db) = ctx.state.lock().await.gatt.remote.get_mut(&(hci, addr)) {
                db.write_acquired.remove(&handle);
            }
            return Err(BluezError::Failed(format!("socketpair: {e}")));
        }
    };
    let ours = async_fd(ours)?;
    let ctx2 = ctx.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 517];
        while let Some(n) = recv_packet(&ours, &mut buf).await {
            if let Err(e) = ctx2.backend.gatt_write(hci, addr, handle, buf[..n].to_vec(), WriteKind::Command).await {
                debug!("{addr}: acquired write to {handle:#x}: {e:?}");
            }
        }
        let had = ctx2.state.lock().await.gatt.remote.get_mut(&(hci, addr)).is_some_and(|d| d.write_acquired.remove(&handle));
        if had {
            emit_acquired(&ctx2, hci, addr, handle, true).await;
        }
    });
    emit_acquired(ctx, hci, addr, handle, true).await;
    Ok((theirs, link_mtu(ctx, hci, addr).await))
}

async fn acquire_notify(ctx: &Ctx, hci: i32, addr: Address, handle: u16, client: OwnedUniqueName) -> Result<(OwnedFd, u16)> {
    {
        let st = ctx.state.lock().await;
        let db = st.gatt.remote.get(&(hci, addr)).ok_or_else(not_connected)?;
        if db.notify_acquired.contains_key(&handle) {
            return Err(BluezError::NotPermitted("Notify acquired".into()));
        }
        if db.notify.get(&handle).is_some_and(|c| !c.is_empty()) {
            return Err(BluezError::NotPermitted("Notify already started".into()));
        }
    }
    let (ours, theirs) = seqpacket_pair().map_err(|e| BluezError::Failed(format!("socketpair: {e}")))?;
    let ours = Arc::new(async_fd(ours)?);
    start_notify(ctx, hci, addr, handle, client.clone()).await?;
    match ctx.state.lock().await.gatt.remote.get_mut(&(hci, addr)) {
        Some(db) => {
            db.notify_acquired.insert(handle, (client.clone(), ours.clone()));
        }
        None => return Err(not_connected()),
    }
    let ctx2 = ctx.clone();
    tokio::spawn(async move {
        // The client only closes its end; anything it writes is dropped.
        let mut buf = [0u8; 64];
        while recv_packet(&ours, &mut buf).await.is_some() {}
        let mine = {
            let mut st = ctx2.state.lock().await;
            let db = st.gatt.remote.get_mut(&(hci, addr));
            db.is_some_and(|d| d.notify_acquired.get(&handle).is_some_and(|(_, fd)| Arc::ptr_eq(fd, &ours))
                && d.notify_acquired.remove(&handle).is_some())
        };
        if mine {
            let _ = stop_notify(&ctx2, hci, addr, handle, &client).await;
            emit_acquired(&ctx2, hci, addr, handle, false).await;
        }
    });
    emit_acquired(ctx, hci, addr, handle, false).await;
    Ok((theirs, link_mtu(ctx, hci, addr).await))
}

fn not_connected() -> BluezError {
    BluezError::NotConnected("Not connected".into())
}

fn not_found() -> BluezError {
    BluezError::Failed("Attribute not found".into())
}

fn offset_of(options: &HashMap<String, Value<'_>>) -> u16 {
    options.get("offset").and_then(|v| u16::try_from(v).ok()).unwrap_or(0)
}

fn slice_from(mut v: Vec<u8>, offset: u16) -> Result<Vec<u8>> {
    let o = offset as usize;
    if o > v.len() {
        return Err(BluezError::InvalidArguments("Invalid offset".into()));
    }
    Ok(v.split_off(o))
}

// ---------------------------------------------------------------------------
// org.bluez.GattService1

pub struct ServiceObj {
    ctx: Ctx,
    hci: i32,
    addr: Address,
    handle: u16,
}

impl ServiceObj {
    async fn service(&self) -> GattService {
        let st = self.ctx.state.lock().await;
        st.gatt
            .remote
            .get(&(self.hci, self.addr))
            .and_then(|d| d.services.iter().find(|s| s.handle == self.handle).cloned())
            .unwrap_or_default()
    }
}

#[interface(name = "org.bluez.GattService1")]
impl ServiceObj {
    #[zbus(property, name = "UUID")]
    async fn uuid(&self) -> String {
        self.service().await.uuid
    }

    #[zbus(property)]
    async fn primary(&self) -> bool {
        self.service().await.primary
    }

    #[zbus(property)]
    async fn device(&self) -> OwnedObjectPath {
        path(device_path(self.hci, &self.addr))
    }

    #[zbus(property)]
    async fn includes(&self) -> Vec<OwnedObjectPath> {
        self.service().await.includes.iter().map(|h| path(service_path(self.hci, &self.addr, *h))).collect()
    }

    #[zbus(property)]
    async fn handle(&self) -> u16 {
        self.handle
    }
}

// ---------------------------------------------------------------------------
// org.bluez.GattCharacteristic1

pub struct CharacteristicObj {
    ctx: Ctx,
    hci: i32,
    addr: Address,
    /// Value handle.
    handle: u16,
}

impl CharacteristicObj {
    async fn get(&self) -> Option<(u16, GattCharacteristic)> {
        let st = self.ctx.state.lock().await;
        let db = st.gatt.remote.get(&(self.hci, self.addr))?;
        db.characteristic(self.handle).map(|(s, c)| (s.handle, c.clone()))
    }

    async fn properties(&self) -> u8 {
        self.get().await.map(|(_, c)| c.properties).unwrap_or(0)
    }
}

#[interface(name = "org.bluez.GattCharacteristic1")]
impl CharacteristicObj {
    async fn read_value(&self, options: HashMap<String, Value<'_>>) -> Result<Vec<u8>> {
        if self.properties().await & prop::READ == 0 {
            return Err(BluezError::NotPermitted("Read not permitted".into()));
        }
        let value = self.ctx.backend.gatt_read(self.hci, self.addr, self.handle, false).await?;
        let changed = {
            let mut st = self.ctx.state.lock().await;
            let db = st.gatt.remote.get_mut(&(self.hci, self.addr)).ok_or_else(not_connected)?;
            db.values.insert(self.handle, value.clone()).as_ref() != Some(&value)
        };
        if changed {
            let p = self.path().await;
            if let Ok(iface) = self.ctx.conn.object_server().interface::<_, Self>(p.as_str()).await {
                let _ = iface.get().await.value_changed(iface.signal_emitter()).await;
            }
        }
        slice_from(value, offset_of(&options))
    }

    async fn write_value(&self, value: Vec<u8>, options: HashMap<String, Value<'_>>) -> Result<()> {
        let props = self.properties().await;
        let requested = options.get("type").and_then(|v| String::try_from(v.try_clone().ok()?).ok());
        let kind = match requested.as_deref() {
            Some("command") => WriteKind::Command,
            Some("request") => WriteKind::Request,
            Some("reliable") => WriteKind::Reliable,
            _ if props & prop::WRITE != 0 => WriteKind::Request,
            _ => WriteKind::Command,
        };
        let allowed = match kind {
            WriteKind::Command => props & prop::WRITE_WITHOUT_RESPONSE != 0,
            WriteKind::Request | WriteKind::Reliable => props & prop::WRITE != 0,
        };
        if !allowed {
            return Err(BluezError::NotPermitted("Write not permitted".into()));
        }
        if offset_of(&options) != 0 {
            return Err(BluezError::NotSupported("Floss writes no offsets".into()));
        }
        self.ctx.backend.gatt_write(self.hci, self.addr, self.handle, value, kind).await
    }

    async fn start_notify(&self, #[zbus(header)] hdr: Header<'_>) -> Result<()> {
        start_notify(&self.ctx, self.hci, self.addr, self.handle, sender(&hdr)?).await
    }

    async fn stop_notify(&self, #[zbus(header)] hdr: Header<'_>) -> Result<()> {
        stop_notify(&self.ctx, self.hci, self.addr, self.handle, &sender(&hdr)?).await
    }

    /// Indications are confirmed by the stack.
    async fn confirm(&self) {}

    async fn acquire_write(&self, _options: HashMap<String, Value<'_>>) -> Result<(zbus::zvariant::OwnedFd, u16)> {
        let (fd, mtu) = acquire_write(&self.ctx, self.hci, self.addr, self.handle).await?;
        Ok((fd.into(), mtu))
    }

    async fn acquire_notify(
        &self,
        _options: HashMap<String, Value<'_>>,
        #[zbus(header)] hdr: Header<'_>,
    ) -> Result<(zbus::zvariant::OwnedFd, u16)> {
        let (fd, mtu) = acquire_notify(&self.ctx, self.hci, self.addr, self.handle, sender(&hdr)?).await?;
        Ok((fd.into(), mtu))
    }

    /// Only on characteristics that can be written without response.
    #[zbus(property)]
    async fn write_acquired(&self) -> zbus::fdo::Result<bool> {
        if self.properties().await & prop::WRITE_WITHOUT_RESPONSE == 0 {
            return Err(crate::tree::unknown("WriteAcquired"));
        }
        let st = self.ctx.state.lock().await;
        Ok(st.gatt.remote.get(&(self.hci, self.addr)).is_some_and(|d| d.write_acquired.contains(&self.handle)))
    }

    /// Only on characteristics that notify or indicate.
    #[zbus(property)]
    async fn notify_acquired(&self) -> zbus::fdo::Result<bool> {
        if self.properties().await & (prop::NOTIFY | prop::INDICATE) == 0 {
            return Err(crate::tree::unknown("NotifyAcquired"));
        }
        let st = self.ctx.state.lock().await;
        Ok(st.gatt.remote.get(&(self.hci, self.addr)).is_some_and(|d| d.notify_acquired.contains_key(&self.handle)))
    }

    #[zbus(property, name = "UUID")]
    async fn uuid(&self) -> String {
        self.get().await.map(|(_, c)| c.uuid).unwrap_or_default()
    }

    #[zbus(property)]
    async fn service(&self) -> OwnedObjectPath {
        let svc = self.get().await.map(|(s, _)| s).unwrap_or(0);
        path(service_path(self.hci, &self.addr, svc))
    }

    /// The cached value; absent before the first read, as in bluetoothd.
    #[zbus(property)]
    async fn value(&self) -> Vec<u8> {
        let st = self.ctx.state.lock().await;
        st.gatt.remote.get(&(self.hci, self.addr)).and_then(|d| d.values.get(&self.handle).cloned()).unwrap_or_default()
    }

    /// Only on characteristics that notify or indicate, as in bluetoothd.
    #[zbus(property)]
    async fn notifying(&self) -> zbus::fdo::Result<bool> {
        if self.properties().await & (prop::NOTIFY | prop::INDICATE) == 0 {
            return Err(crate::tree::unknown("Notifying"));
        }
        let st = self.ctx.state.lock().await;
        Ok(st
            .gatt
            .remote
            .get(&(self.hci, self.addr))
            .and_then(|d| d.notify.get(&self.handle))
            .is_some_and(|c| !c.is_empty()))
    }

    #[zbus(property)]
    async fn flags(&self) -> Vec<String> {
        char_flags(self.properties().await)
    }

    #[zbus(property, name = "MTU")]
    async fn mtu(&self) -> u16 {
        let st = self.ctx.state.lock().await;
        st.gatt.remote.get(&(self.hci, self.addr)).map(|d| d.mtu).filter(|m| *m != 0).unwrap_or(23)
    }

    /// The declaration handle, as in bluetoothd.
    #[zbus(property)]
    async fn handle(&self) -> u16 {
        self.handle.saturating_sub(1)
    }
}

impl CharacteristicObj {
    async fn path(&self) -> String {
        let svc = self.get().await.map(|(s, _)| s).unwrap_or(0);
        char_path(self.hci, &self.addr, svc, self.handle)
    }
}

// ---------------------------------------------------------------------------
// org.bluez.GattDescriptor1

pub struct DescriptorObj {
    ctx: Ctx,
    hci: i32,
    addr: Address,
    handle: u16,
}

impl DescriptorObj {
    async fn get(&self) -> Option<(u16, u16, GattDescriptor)> {
        let st = self.ctx.state.lock().await;
        let db = st.gatt.remote.get(&(self.hci, self.addr))?;
        db.descriptor(self.handle).map(|(s, c, d)| (s.handle, c.handle, d.clone()))
    }
}

#[interface(name = "org.bluez.GattDescriptor1")]
impl DescriptorObj {
    async fn read_value(&self, options: HashMap<String, Value<'_>>) -> Result<Vec<u8>> {
        let value = self.ctx.backend.gatt_read(self.hci, self.addr, self.handle, true).await?;
        if let Some(db) = self.ctx.state.lock().await.gatt.remote.get_mut(&(self.hci, self.addr)) {
            db.values.insert(self.handle, value.clone());
        }
        slice_from(value, offset_of(&options))
    }

    async fn write_value(&self, value: Vec<u8>, options: HashMap<String, Value<'_>>) -> Result<()> {
        if offset_of(&options) != 0 {
            return Err(BluezError::NotSupported("Floss writes no offsets".into()));
        }
        // bluetoothd keeps the CCCD to itself (StartNotify).
        if self.get().await.is_some_and(|(_, _, d)| d.uuid == CCCD_UUID) {
            return Err(BluezError::NotPermitted("Use StartNotify".into()));
        }
        self.ctx.backend.gatt_write_descriptor(self.hci, self.addr, self.handle, value).await
    }

    #[zbus(property, name = "UUID")]
    async fn uuid(&self) -> String {
        self.get().await.map(|(_, _, d)| d.uuid).unwrap_or_default()
    }

    #[zbus(property)]
    async fn characteristic(&self) -> OwnedObjectPath {
        let (s, c) = self.get().await.map(|(s, c, _)| (s, c)).unwrap_or((0, 0));
        path(char_path(self.hci, &self.addr, s, c))
    }

    #[zbus(property)]
    async fn value(&self) -> Vec<u8> {
        let st = self.ctx.state.lock().await;
        st.gatt.remote.get(&(self.hci, self.addr)).and_then(|d| d.values.get(&self.handle).cloned()).unwrap_or_default()
    }

    // No Flags: bluetoothd has none on remote descriptors.

    #[zbus(property)]
    async fn handle(&self) -> u16 {
        self.handle
    }
}

/// Props of a GATT object at `path`, whichever kind it is.
pub async fn props_at(
    os: &zbus::ObjectServer,
    conn: &Connection,
    path: &str,
) -> Vec<Option<(String, HashMap<String, zbus::zvariant::OwnedValue>)>> {
    use crate::tree::props_of;
    vec![
        props_of::<ServiceObj>(os, conn, path).await,
        props_of::<CharacteristicObj>(os, conn, path).await,
        props_of::<DescriptorObj>(os, conn, path).await,
    ]
}

/// Whether a device is one we talk GATT to on Connect.
pub async fn wants_gatt_connect(ctx: &Ctx, hci: i32, addr: Address) -> bool {
    let st = ctx.state.lock().await;
    st.devices.get(&(hci, addr)).is_some_and(|d| is_le(d.device_type, d.class))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_like_bluez() {
        let a: Address = "00:11:22:33:44:55".parse().unwrap();
        assert_eq!(service_path(0, &a, 0x10), "/org/bluez/hci0/dev_00_11_22_33_44_55/service0010");
        assert_eq!(char_path(0, &a, 0x10, 0x12), "/org/bluez/hci0/dev_00_11_22_33_44_55/service0010/char0011");
        assert_eq!(
            desc_path(0, &a, 0x10, 0x12, 0x13),
            "/org/bluez/hci0/dev_00_11_22_33_44_55/service0010/char0011/desc0013"
        );
    }

    #[test]
    fn flags_from_properties() {
        assert_eq!(char_flags(0x1a), ["read", "write", "notify"]);
        assert!(char_flags(0).is_empty());
    }
}
