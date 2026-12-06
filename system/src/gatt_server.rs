//! `org.bluez.GattManager1` on `/org/bluez/hciN`: local GATT services that
//! BlueZ applications export (GattService1/GattCharacteristic1/
//! GattDescriptor1 under an ObjectManager), served through Floss' GATT
//! server.
//!
//! The shim reads the application's objects once at RegisterApplication,
//! adds them to Floss' database and from then on forwards remote reads and
//! writes to the application's ReadValue/WriteValue. Like bluetoothd it
//! adds a Client Characteristic Configuration descriptor to every
//! characteristic that notifies or indicates and keeps it itself: the first
//! subscriber makes it call the application's StartNotify, the last one
//! leaving StopNotify, and every PropertiesChanged of the characteristic's
//! Value goes out to the subscribers.

use crate::address::{device_path, Address};
use crate::backend::{AttStatus, Event, GattCharacteristic, GattDescriptor, GattService, ServerRequest};
use crate::error::{BluezError, Result};
use crate::gatt::{prop, CCCD_UUID};
use crate::tree::{sender, Ctx};
use futures_util::StreamExt;
use log::{debug, info, warn};
use std::collections::{BTreeMap, HashMap};
use zbus::message::Header;
use zbus::names::{OwnedUniqueName, UniqueName};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::{interface, MatchRule, MessageStream};

/// Attribute permissions as Floss (Android) takes them.
pub mod perm {
    pub const READ: u32 = 0x01;
    pub const READ_ENCRYPTED: u32 = 0x02;
    pub const READ_ENCRYPTED_MITM: u32 = 0x04;
    pub const WRITE: u32 = 0x10;
    pub const WRITE_ENCRYPTED: u32 = 0x20;
    pub const WRITE_ENCRYPTED_MITM: u32 = 0x40;
    pub const WRITE_SIGNED: u32 = 0x80;
}

/// ATT error codes (Core Vol 3 Part F 3.4.1.1).
mod att {
    pub const READ_NOT_PERMITTED: u8 = 0x02;
    pub const WRITE_NOT_PERMITTED: u8 = 0x03;
    pub const REQUEST_NOT_SUPPORTED: u8 = 0x06;
    pub const INVALID_OFFSET: u8 = 0x07;
    pub const INSUFFICIENT_AUTHORIZATION: u8 = 0x08;
    pub const ATTRIBUTE_NOT_FOUND: u8 = 0x0a;
    pub const INVALID_ATTRIBUTE_VALUE_LENGTH: u8 = 0x0d;
    pub const UNLIKELY_ERROR: u8 = 0x0e;
    pub const CCCD_IMPROPERLY_CONFIGURED: u8 = 0xfd;
}

/// Properties and permissions for BlueZ' characteristic/descriptor Flags.
pub fn flags_to_floss(flags: &[String]) -> (u8, u32) {
    let (mut p, mut m) = (0u8, 0u32);
    for f in flags {
        match f.as_str() {
            "broadcast" => p |= prop::BROADCAST,
            "read" => {
                p |= prop::READ;
                m |= perm::READ
            }
            "encrypt-read" => {
                p |= prop::READ;
                m |= perm::READ_ENCRYPTED
            }
            "encrypt-authenticated-read" | "secure-read" => {
                p |= prop::READ;
                m |= perm::READ_ENCRYPTED_MITM
            }
            "write-without-response" => {
                p |= prop::WRITE_WITHOUT_RESPONSE;
                m |= perm::WRITE
            }
            "write" => {
                p |= prop::WRITE;
                m |= perm::WRITE
            }
            "encrypt-write" => {
                p |= prop::WRITE;
                m |= perm::WRITE_ENCRYPTED
            }
            "encrypt-authenticated-write" | "secure-write" => {
                p |= prop::WRITE;
                m |= perm::WRITE_ENCRYPTED_MITM
            }
            "authenticated-signed-writes" => {
                p |= prop::SIGNED_WRITE;
                m |= perm::WRITE_SIGNED
            }
            "notify" => p |= prop::NOTIFY,
            "indicate" => p |= prop::INDICATE,
            "extended-properties" | "reliable-write" | "writable-auxiliaries" => p |= prop::EXTENDED,
            other => debug!("ignoring GATT flag {other}"),
        }
    }
    (p, m)
}

#[derive(Clone, Debug)]
enum Attr {
    Characteristic { path: OwnedObjectPath, properties: u8, cccd: Option<u16> },
    Descriptor { path: OwnedObjectPath },
    /// The CCCD we keep for a characteristic (its value handle).
    Cccd { characteristic: u16 },
}

struct App {
    hci: i32,
    owner: OwnedUniqueName,
    root: OwnedObjectPath,
    /// Start handles of its services in Floss.
    services: Vec<u16>,
    /// Handle → what is behind it.
    attrs: BTreeMap<u16, Attr>,
    watcher: Option<tokio::task::JoinHandle<()>>,
}

impl App {
    fn char_by_path(&self, path: &str) -> Option<(u16, u8)> {
        self.attrs.iter().find_map(|(h, a)| match a {
            Attr::Characteristic { path: p, properties, .. } if p.as_str() == path => Some((*h, *properties)),
            _ => None,
        })
    }
}

#[derive(Default)]
pub struct ServerState {
    apps: Vec<App>,
    /// CCCD values written by remote clients: (hci, device, CCCD handle).
    cccd: BTreeMap<(i32, Address, u16), u16>,
    mtu: HashMap<(i32, Address), u16>,
    /// Prepared writes waiting for Execute Write.
    prepared: HashMap<(i32, Address), Vec<(u16, u16, Vec<u8>)>>,
}

impl ServerState {
    fn attr(&self, hci: i32, handle: u16) -> Option<(OwnedUniqueName, Attr)> {
        self.apps
            .iter()
            .filter(|a| a.hci == hci)
            .find_map(|a| a.attrs.get(&handle).map(|at| (a.owner.clone(), at.clone())))
    }

    /// Whether any remote device still subscribes to this CCCD.
    fn subscribed(&self, hci: i32, cccd: u16) -> bool {
        self.cccd.iter().any(|((h, _, c), v)| *h == hci && *c == cccd && *v != 0)
    }
}

// ---------------------------------------------------------------------------
// Reading the application

type Managed = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

fn prop_str(p: &HashMap<String, OwnedValue>, k: &str) -> Option<String> {
    p.get(k).and_then(|v| String::try_from(v.try_clone().ok()?).ok())
}

fn prop_path(p: &HashMap<String, OwnedValue>, k: &str) -> Option<String> {
    p.get(k).and_then(|v| OwnedObjectPath::try_from(v.try_clone().ok()?).ok()).map(|o| o.to_string())
}

fn prop_flags(p: &HashMap<String, OwnedValue>) -> Vec<String> {
    p.get("Flags").and_then(|v| Vec::<String>::try_from(v.try_clone().ok()?).ok()).unwrap_or_default()
}

/// One service of an application: what to give Floss, and for every
/// characteristic/descriptor (in the same order) its object path.
pub struct Layout {
    pub service: GattService,
    /// Per characteristic: its path, and per descriptor its path (None for
    /// the CCCD the shim adds).
    pub paths: Vec<(String, Vec<Option<String>>)>,
}

fn normalize_uuid(u: &str) -> Result<String> {
    let le = crate::advertising::uuid_le(u).ok_or_else(|| BluezError::InvalidArguments(format!("bad UUID {u}")))?;
    let mut b = le.clone();
    b.reverse();
    let full: Vec<u8> = match b.len() {
        2 => [&[0, 0][..], &b, &[0, 0, 0x10, 0, 0x80, 0, 0, 0x80, 0x5f, 0x9b, 0x34, 0xfb]].concat(),
        4 => [&b[..], &[0, 0, 0x10, 0, 0x80, 0, 0, 0x80, 0x5f, 0x9b, 0x34, 0xfb]].concat(),
        _ => b,
    };
    let h: String = full.iter().map(|x| format!("{x:02x}")).collect();
    Ok(format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32]))
}

/// Turns GetManagedObjects of an application into services for Floss.
pub fn layout(root: &str, objects: &Managed) -> Result<Vec<Layout>> {
    let under = |p: &str| p == root || p.starts_with(&format!("{}/", root.trim_end_matches('/')));
    let mut paths: Vec<&OwnedObjectPath> = objects.keys().filter(|p| under(p.as_str())).collect();
    paths.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let of = |iface: &str| -> Vec<(String, &HashMap<String, OwnedValue>)> {
        paths.iter().filter_map(|p| objects[*p].get(iface).map(|props| (p.to_string(), props))).collect()
    };
    let services = of("org.bluez.GattService1");
    let chars = of("org.bluez.GattCharacteristic1");
    let descs = of("org.bluez.GattDescriptor1");
    if services.is_empty() {
        return Err(BluezError::InvalidArguments("No services in the application".into()));
    }
    let mut out = vec![];
    for (spath, sprops) in services {
        let uuid = normalize_uuid(&prop_str(sprops, "UUID").ok_or_else(|| BluezError::InvalidArguments("service without UUID".into()))?)?;
        let primary = sprops.get("Primary").and_then(|v| bool::try_from(v).ok()).unwrap_or(true);
        let mut service = GattService { uuid, primary, ..Default::default() };
        let mut char_paths = vec![];
        for (cpath, cprops) in chars.iter().filter(|(_, p)| prop_path(p, "Service").as_deref() == Some(spath.as_str())) {
            let uuid = normalize_uuid(&prop_str(cprops, "UUID").ok_or_else(|| BluezError::InvalidArguments("characteristic without UUID".into()))?)?;
            let (properties, permissions) = flags_to_floss(&prop_flags(cprops));
            let mut c = GattCharacteristic { uuid, properties, permissions, ..Default::default() };
            let mut desc_paths = vec![];
            for (dpath, dprops) in descs.iter().filter(|(_, p)| prop_path(p, "Characteristic").as_deref() == Some(cpath.as_str())) {
                let uuid = normalize_uuid(&prop_str(dprops, "UUID").ok_or_else(|| BluezError::InvalidArguments("descriptor without UUID".into()))?)?;
                if uuid == CCCD_UUID {
                    // bluetoothd does not take a CCCD from applications.
                    continue;
                }
                let (_, permissions) = flags_to_floss(&prop_flags(dprops));
                c.descriptors.push(GattDescriptor { uuid, handle: 0, permissions });
                desc_paths.push(Some(dpath.clone()));
            }
            if properties & (prop::NOTIFY | prop::INDICATE) != 0 {
                c.descriptors.push(GattDescriptor {
                    uuid: CCCD_UUID.into(),
                    handle: 0,
                    permissions: perm::READ | perm::WRITE,
                });
                desc_paths.push(None);
            }
            service.characteristics.push(c);
            char_paths.push((cpath.clone(), desc_paths));
        }
        out.push(Layout { service, paths: char_paths });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// org.bluez.GattManager1

pub struct GattManager {
    ctx: Ctx,
    hci: i32,
}

impl GattManager {
    pub fn new(ctx: Ctx, hci: i32) -> Self {
        GattManager { ctx, hci }
    }
}

#[interface(name = "org.bluez.GattManager1")]
impl GattManager {
    async fn register_application(
        &self,
        application: ObjectPath<'_>,
        _options: HashMap<String, Value<'_>>,
        #[zbus(header)] hdr: Header<'_>,
    ) -> Result<()> {
        let owner = sender(&hdr)?;
        {
            let st = self.ctx.state.lock().await;
            if st.gatt_server.apps.iter().any(|a| a.owner == owner && a.root.as_str() == application.as_str()) {
                return Err(BluezError::AlreadyExists("Already Exists".into()));
            }
        }
        let reply = self
            .ctx
            .conn
            .call_method(
                Some(UniqueName::from(&owner)),
                &application,
                Some("org.freedesktop.DBus.ObjectManager"),
                "GetManagedObjects",
                &(),
            )
            .await
            .map_err(|e| BluezError::Failed(format!("reading the application: {e}")))?;
        let objects: Managed = reply.body().deserialize()?;
        let layouts = layout(application.as_str(), &objects)?;

        let mut app = App {
            hci: self.hci,
            owner: owner.clone(),
            root: application.clone().into(),
            services: vec![],
            attrs: BTreeMap::new(),
            watcher: None,
        };
        for l in layouts {
            match self.ctx.backend.server_add_service(self.hci, l.service.clone()).await {
                Ok(added) => {
                    app.services.push(added.handle);
                    record(&mut app, &l, &added);
                }
                Err(e) => {
                    for h in &app.services {
                        let _ = self.ctx.backend.server_remove_service(self.hci, *h).await;
                    }
                    return Err(e);
                }
            }
        }
        info!("hci{}: GATT application {owner}{application}: services at {:x?}", self.hci, app.services);
        app.watcher = Some(watch_values(self.ctx.clone(), self.hci, owner, application.into()).await?);
        self.ctx.state.lock().await.gatt_server.apps.push(app);
        Ok(())
    }

    async fn unregister_application(&self, application: ObjectPath<'_>, #[zbus(header)] hdr: Header<'_>) -> Result<()> {
        let owner = sender(&hdr)?;
        let app = {
            let mut st = self.ctx.state.lock().await;
            let i = st.gatt_server.apps.iter().position(|a| {
                a.hci == self.hci && a.owner == owner && a.root.as_str() == application.as_str()
            });
            i.map(|i| st.gatt_server.apps.remove(i))
        };
        let app = app.ok_or_else(|| BluezError::DoesNotExist("Does Not Exist".into()))?;
        drop_app(&self.ctx, app).await;
        Ok(())
    }
}

/// Remembers which handle Floss gave to which object of the application.
fn record(app: &mut App, l: &Layout, added: &GattService) {
    for ((cpath, dpaths), c) in l.paths.iter().zip(&added.characteristics) {
        let mut cccd = None;
        for (dpath, d) in dpaths.iter().zip(&c.descriptors) {
            match dpath {
                Some(p) => {
                    app.attrs.insert(d.handle, Attr::Descriptor { path: ObjectPath::try_from(p.as_str()).unwrap().into() });
                }
                None => {
                    cccd = Some(d.handle);
                    app.attrs.insert(d.handle, Attr::Cccd { characteristic: c.handle });
                }
            }
        }
        app.attrs.insert(
            c.handle,
            Attr::Characteristic { path: ObjectPath::try_from(cpath.as_str()).unwrap().into(), properties: c.properties, cccd },
        );
    }
}

async fn drop_app(ctx: &Ctx, app: App) {
    if let Some(w) = &app.watcher {
        w.abort();
    }
    for h in &app.services {
        if let Err(e) = ctx.backend.server_remove_service(app.hci, *h).await {
            warn!("removing GATT service {h:#x}: {e:?}");
        }
    }
    let mut st = ctx.state.lock().await;
    let cccds: Vec<u16> = app.attrs.iter().filter(|(_, a)| matches!(a, Attr::Cccd { .. })).map(|(h, _)| *h).collect();
    st.gatt_server.cccd.retain(|(hci, _, c), _| !(*hci == app.hci && cccds.contains(c)));
    info!("hci{}: GATT application {}{} gone", app.hci, app.owner, app.root);
}

/// A D-Bus client left: drop its applications.
pub async fn client_gone(ctx: &Ctx, name: &OwnedUniqueName) {
    let gone: Vec<App> = {
        let mut st = ctx.state.lock().await;
        let (gone, keep) = std::mem::take(&mut st.gatt_server.apps).into_iter().partition(|a| a.owner == *name);
        st.gatt_server.apps = keep;
        gone
    };
    for app in gone {
        drop_app(ctx, app).await;
    }
}

/// Sends every Value change of the application's characteristics to the
/// remote devices that subscribed.
async fn watch_values(
    ctx: Ctx,
    hci: i32,
    owner: OwnedUniqueName,
    root: OwnedObjectPath,
) -> Result<tokio::task::JoinHandle<()>> {
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(owner.clone())?
        .interface("org.freedesktop.DBus.Properties")?
        .member("PropertiesChanged")?
        .path_namespace(root.clone())?
        .build();
    let mut stream = MessageStream::for_match_rule(rule, &ctx.conn, None).await?;
    Ok(tokio::spawn(async move {
        while let Some(Ok(msg)) = stream.next().await {
            let Some(path) = msg.header().path().map(|p| p.to_string()) else { continue };
            let Ok((iface, changed, _)) =
                msg.body().deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
            else {
                continue;
            };
            if iface != "org.bluez.GattCharacteristic1" {
                continue;
            }
            let Some(value) = changed.get("Value").and_then(|v| Vec::<u8>::try_from(v.try_clone().ok()?).ok()) else {
                continue;
            };
            notify_subscribers(&ctx, hci, &owner, &path, value).await;
        }
    }))
}

async fn notify_subscribers(ctx: &Ctx, hci: i32, owner: &OwnedUniqueName, path: &str, value: Vec<u8>) {
    let targets: Vec<(Address, u16, bool)> = {
        let st = ctx.state.lock().await;
        let Some(app) = st.gatt_server.apps.iter().find(|a| a.hci == hci && a.owner == *owner) else { return };
        let Some((handle, _)) = app.char_by_path(path) else { return };
        let Some(Attr::Characteristic { cccd: Some(cccd), .. }) = app.attrs.get(&handle) else { return };
        st.gatt_server
            .cccd
            .iter()
            .filter(|((h, _, c), v)| *h == hci && c == cccd && **v != 0)
            // Indicate only when notifications are not enabled.
            .map(|((_, a, _), v)| (*a, handle, *v & 1 == 0))
            .collect()
    };
    for (addr, handle, confirm) in targets {
        debug!("{addr}: {} {handle:#x} ({} bytes)", if confirm { "indication" } else { "notification" }, value.len());
        if let Err(e) = ctx.backend.server_notify(hci, addr, handle, confirm, value.clone()).await {
            debug!("{addr}: notification failed: {e:?}");
        }
    }
}

// ---------------------------------------------------------------------------
// Requests from remote clients

pub async fn handle_event(ctx: &Ctx, ev: Event) {
    match ev {
        Event::GattServerRequest { hci, address, request_id, request } => {
            let ctx = ctx.clone();
            // The application may take its time; don't hold up the loop.
            tokio::spawn(async move { serve(&ctx, hci, address, request_id, request).await });
        }
        Event::GattServerConnection { hci, address, connected } => {
            if !connected {
                device_left(ctx, hci, address).await;
            }
        }
        Event::GattServerMtu { hci, address, mtu } => {
            ctx.state.lock().await.gatt_server.mtu.insert((hci, address), mtu);
        }
        _ => {}
    }
}

/// A remote client disconnected: its subscriptions end (we keep no CCCD
/// state across connections, also not for bonded devices).
async fn device_left(ctx: &Ctx, hci: i32, addr: Address) {
    let cccds: Vec<u16> = {
        let mut st = ctx.state.lock().await;
        st.gatt_server.mtu.remove(&(hci, addr));
        st.gatt_server.prepared.remove(&(hci, addr));
        let mine: Vec<u16> =
            st.gatt_server.cccd.keys().filter(|(h, a, _)| *h == hci && *a == addr).map(|(_, _, c)| *c).collect();
        mine
    };
    for c in cccds {
        set_cccd(ctx, hci, addr, c, 0).await;
    }
}

fn options(ctx_mtu: u16, hci: i32, addr: Address, offset: u16, kind: Option<&str>) -> HashMap<&'static str, Value<'static>> {
    let mut o: HashMap<&'static str, Value<'static>> = HashMap::new();
    o.insert("offset", Value::from(offset));
    o.insert("mtu", Value::from(ctx_mtu));
    o.insert("link", Value::from("LE"));
    if let Ok(p) = ObjectPath::try_from(device_path(hci, &addr)) {
        o.insert("device", Value::from(p));
    }
    if let Some(k) = kind {
        o.insert("type", Value::from(k.to_string()));
    }
    o
}

/// The ATT error for an application's D-Bus error.
fn att_error(e: &zbus::Error, write: bool) -> AttStatus {
    let name = match e {
        zbus::Error::MethodError(name, _, _) => name.as_str().to_string(),
        _ => return att::UNLIKELY_ERROR,
    };
    match name.trim_start_matches("org.bluez.Error.") {
        "NotPermitted" if write => att::WRITE_NOT_PERMITTED,
        "NotPermitted" => att::READ_NOT_PERMITTED,
        "NotAuthorized" => att::INSUFFICIENT_AUTHORIZATION,
        "NotSupported" => att::REQUEST_NOT_SUPPORTED,
        "InvalidOffset" => att::INVALID_OFFSET,
        "InvalidValueLength" => att::INVALID_ATTRIBUTE_VALUE_LENGTH,
        "ImproperlyConfigured" => att::CCCD_IMPROPERLY_CONFIGURED,
        other => {
            // Applications may return an ATT code directly: org.bluez.Error.0x80 …
            u8::from_str_radix(other.trim_start_matches("0x"), 16).unwrap_or(att::UNLIKELY_ERROR)
        }
    }
}

async fn call_app(
    ctx: &Ctx,
    owner: &OwnedUniqueName,
    path: &OwnedObjectPath,
    iface: &str,
    method: &str,
    body: &(impl serde::Serialize + zbus::zvariant::DynamicType),
) -> zbus::Result<zbus::Message> {
    ctx.conn.call_method(Some(UniqueName::from(owner)), path, Some(iface), method, body).await
}

fn iface_of(a: &Attr) -> &'static str {
    match a {
        Attr::Descriptor { .. } => "org.bluez.GattDescriptor1",
        _ => "org.bluez.GattCharacteristic1",
    }
}

async fn serve(ctx: &Ctx, hci: i32, addr: Address, request_id: i32, request: ServerRequest) {
    let mtu = ctx.state.lock().await.gatt_server.mtu.get(&(hci, addr)).copied().unwrap_or(23);
    let (status, offset, value) = match request {
        ServerRequest::Read { handle, offset } => {
            // Not inside the match: the guard would live through it.
            let attr = ctx.state.lock().await.gatt_server.attr(hci, handle);
            match attr {
            None => (att::ATTRIBUTE_NOT_FOUND, offset, vec![]),
            Some((_, Attr::Cccd { .. })) => {
                let v = ctx.state.lock().await.gatt_server.cccd.get(&(hci, addr, handle)).copied().unwrap_or(0);
                (0, offset, v.to_le_bytes().get(offset as usize..).unwrap_or_default().to_vec())
            }
            Some((owner, a @ (Attr::Characteristic { .. } | Attr::Descriptor { .. }))) => {
                let path = match &a {
                    Attr::Characteristic { path, .. } | Attr::Descriptor { path } => path.clone(),
                    Attr::Cccd { .. } => unreachable!(),
                };
                let opts = options(mtu, hci, addr, offset, None);
                match call_app(ctx, &owner, &path, iface_of(&a), "ReadValue", &(opts,)).await {
                    Ok(m) => match m.body().deserialize::<Vec<u8>>() {
                        Ok(v) => (0, offset, v),
                        Err(_) => (att::UNLIKELY_ERROR, offset, vec![]),
                    },
                    Err(e) => {
                        debug!("ReadValue {path}: {e}");
                        (att_error(&e, false), offset, vec![])
                    }
                }
            }
            }
        }
        ServerRequest::Write { handle, offset, value, need_response, prepare } => {
            if prepare {
                // Answer at once (echo), apply at Execute Write.
                ctx.state.lock().await.gatt_server.prepared.entry((hci, addr)).or_default().push((handle, offset, value.clone()));
                (0, offset, value)
            } else {
                let status = write(ctx, hci, addr, handle, offset, value, if need_response { "request" } else { "command" }, mtu).await;
                if !need_response {
                    return;
                }
                (status, offset, vec![])
            }
        }
        ServerRequest::Execute { execute } => {
            let queued = ctx.state.lock().await.gatt_server.prepared.remove(&(hci, addr)).unwrap_or_default();
            let mut status = 0;
            if execute {
                for (handle, offset, value) in queued {
                    status = write(ctx, hci, addr, handle, offset, value, "reliable", mtu).await;
                    if status != 0 {
                        break;
                    }
                }
            }
            (status, 0, vec![])
        }
    };
    if let Err(e) = ctx.backend.server_respond(hci, addr, request_id, status, offset, value).await {
        warn!("{addr}: GATT server response: {e:?}");
    }
}

#[allow(clippy::too_many_arguments)]
async fn write(ctx: &Ctx, hci: i32, addr: Address, handle: u16, offset: u16, value: Vec<u8>, kind: &str, mtu: u16) -> AttStatus {
    let attr = ctx.state.lock().await.gatt_server.attr(hci, handle);
    let Some((owner, attr)) = attr else {
        return att::ATTRIBUTE_NOT_FOUND;
    };
    match attr {
        Attr::Cccd { .. } => {
            if offset != 0 || value.len() != 2 {
                return att::INVALID_ATTRIBUTE_VALUE_LENGTH;
            }
            set_cccd(ctx, hci, addr, handle, u16::from_le_bytes([value[0], value[1]])).await;
            0
        }
        a @ (Attr::Characteristic { .. } | Attr::Descriptor { .. }) => {
            let path = match &a {
                Attr::Characteristic { path, .. } | Attr::Descriptor { path } => path.clone(),
                Attr::Cccd { .. } => unreachable!(),
            };
            let opts = options(mtu, hci, addr, offset, Some(kind));
            match call_app(ctx, &owner, &path, iface_of(&a), "WriteValue", &(value, opts)).await {
                Ok(_) => 0,
                Err(e) => {
                    debug!("WriteValue {path}: {e}");
                    att_error(&e, true)
                }
            }
        }
    }
}

/// A remote client (un)subscribed. The first subscriber starts the
/// application's notifications, the last one stops them.
async fn set_cccd(ctx: &Ctx, hci: i32, addr: Address, cccd: u16, value: u16) {
    let call = {
        let mut st = ctx.state.lock().await;
        let before = st.gatt_server.subscribed(hci, cccd);
        if value == 0 {
            st.gatt_server.cccd.remove(&(hci, addr, cccd));
        } else {
            st.gatt_server.cccd.insert((hci, addr, cccd), value);
        }
        let after = st.gatt_server.subscribed(hci, cccd);
        let target = st.gatt_server.attr(hci, cccd).and_then(|(owner, a)| match a {
            Attr::Cccd { characteristic } => match st.gatt_server.attr(hci, characteristic) {
                Some((_, Attr::Characteristic { path, .. })) => Some((owner, path)),
                _ => None,
            },
            _ => None,
        });
        match (before, after, target) {
            (false, true, Some(t)) => Some(("StartNotify", t)),
            (true, false, Some(t)) => Some(("StopNotify", t)),
            _ => None,
        }
    };
    if let Some((method, (owner, path))) = call {
        debug!("{addr}: {method} on {owner}{path}");
        if let Err(e) = call_app(ctx, &owner, &path, "org.bluez.GattCharacteristic1", method, &()).await {
            debug!("{method} {path}: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_map_to_floss() {
        let f = |v: &[&str]| flags_to_floss(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(f(&["read", "notify"]), (prop::READ | prop::NOTIFY, perm::READ));
        assert_eq!(f(&["write-without-response"]), (prop::WRITE_WITHOUT_RESPONSE, perm::WRITE));
        assert_eq!(f(&["encrypt-read", "write"]), (prop::READ | prop::WRITE, perm::READ_ENCRYPTED | perm::WRITE));
    }

    #[test]
    fn uuids_normalized() {
        assert_eq!(normalize_uuid("180D").unwrap(), "0000180d-0000-1000-8000-00805f9b34fb");
        assert_eq!(
            normalize_uuid("6E400001-B5A3-F393-E0A9-E50E24DCCA9E").unwrap(),
            "6e400001-b5a3-f393-e0a9-e50e24dcca9e"
        );
    }
}
