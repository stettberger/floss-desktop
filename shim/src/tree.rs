//! The org.bluez object tree.
//!
//! Exports `/org/bluez` (AgentManager1), `/org/bluez/hciN` (Adapter1) and
//! `/org/bluez/hciN/dev_…` (Device1, Battery1) and keeps them in sync with
//! [`Event`]s from the backend. All property values live in [`State`]; the
//! interface objects only hold their key and read from it.

use crate::address::{adapter_path, device_path, parse_device_path, Address};
use crate::backend::{AdapterInfo, AddressType, Backend, DeviceInfo, Event, PairingReply, PairingRequest};
use crate::error::{BluezError, Result};
use log::{debug, info, warn};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use tokio::sync::{oneshot, Mutex};
use zbus::message::Header;
use zbus::names::{OwnedUniqueName, UniqueName};
use zbus::object_server::{Interface, ObjectServer, SignalEmitter};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::{interface, Connection};

#[derive(Default)]
pub struct State {
    pub adapters: BTreeMap<i32, AdapterInfo>,
    pub devices: BTreeMap<(i32, Address), DeviceInfo>,
    /// Trusted/Blocked do not exist in Floss; kept here (not persisted yet).
    pub trusted: BTreeSet<Address>,
    pub blocked: BTreeSet<Address>,
    /// Pairable is a BlueZ-only notion as well.
    pub pairable: BTreeMap<i32, bool>,
    /// Adapter aliases by adapter address. Floss sets its name back to
    /// "Floss" on every enable; bluetoothd keeps the alias, so the shim
    /// stores it and applies it again at power on.
    pub aliases: BTreeMap<Address, String>,
    /// Alias for adapters without a stored one: the host name, like
    /// bluetoothd's default `Name = %h`.
    pub default_alias: String,
    /// Where trusted/blocked are persisted (None in tests).
    pub persist: Option<std::path::PathBuf>,
    pub agents: Vec<Agent>,
    pub default_agent: Option<(OwnedUniqueName, OwnedObjectPath)>,
    pending_pair: HashMap<(i32, Address), oneshot::Sender<u32>>,
}

#[derive(Clone, Debug)]
pub struct Agent {
    pub owner: OwnedUniqueName,
    pub path: OwnedObjectPath,
    #[allow(dead_code)] // not used for decisions yet
    pub capability: String,
}

impl State {
    /// Loads trusted/blocked addresses ("trusted AA:BB:…" per line).
    pub fn load(path: std::path::PathBuf) -> State {
        let mut st = State { persist: Some(path.clone()), ..Default::default() };
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                match line.split_once(' ') {
                    Some(("trusted", a)) => { a.parse().map(|a| st.trusted.insert(a)).ok(); }
                    Some(("blocked", a)) => { a.parse().map(|a| st.blocked.insert(a)).ok(); }
                    Some(("alias", rest)) => {
                        if let Some((a, name)) = rest.split_once(' ') {
                            a.parse().map(|a| st.aliases.insert(a, name.to_string())).ok();
                        }
                    }
                    _ => {}
                }
            }
        }
        st
    }

    fn save(&self) {
        let Some(path) = &self.persist else { return };
        let mut out = String::new();
        for a in &self.trusted { out += &format!("trusted {a}\n"); }
        for a in &self.blocked { out += &format!("blocked {a}\n"); }
        for (a, name) in &self.aliases { out += &format!("alias {a} {}\n", name.replace('\n', " ")); }
        let tmp = path.with_extension("tmp");
        if let Err(e) = std::fs::write(&tmp, out).and_then(|_| std::fs::rename(&tmp, path)) {
            warn!("saving {}: {e}", path.display());
        }
    }
}

pub struct Shared {
    pub conn: Connection,
    pub backend: Arc<dyn Backend>,
    pub state: Mutex<State>,
}

pub type Ctx = Arc<Shared>;

fn unknown(prop: &str) -> zbus::fdo::Error {
    zbus::fdo::Error::InvalidArgs(format!("No such property '{prop}'"))
}

fn fdo(e: BluezError) -> zbus::fdo::Error {
    zbus::fdo::Error::Failed(format!("{e:?}"))
}

// ---------------------------------------------------------------------------
// org.bluez.AgentManager1 at /org/bluez

pub struct AgentManager {
    ctx: Ctx,
}

#[interface(name = "org.bluez.AgentManager1")]
impl AgentManager {
    async fn register_agent(
        &self,
        agent: ObjectPath<'_>,
        capability: String,
        #[zbus(header)] hdr: Header<'_>,
    ) -> Result<()> {
        let owner = sender(&hdr)?;
        let mut st = self.ctx.state.lock().await;
        if st.agents.iter().any(|a| a.owner == owner && a.path.as_str() == agent.as_str()) {
            return Err(BluezError::AlreadyExists("agent already registered".into()));
        }
        info!("agent registered: {owner} {agent} ({capability})");
        st.agents.push(Agent { owner, path: agent.into(), capability });
        Ok(())
    }

    async fn unregister_agent(&self, agent: ObjectPath<'_>, #[zbus(header)] hdr: Header<'_>) -> Result<()> {
        let owner = sender(&hdr)?;
        let mut st = self.ctx.state.lock().await;
        let before = st.agents.len();
        st.agents.retain(|a| !(a.owner == owner && a.path.as_str() == agent.as_str()));
        if st.agents.len() == before {
            return Err(BluezError::DoesNotExist("no such agent".into()));
        }
        if st.default_agent.as_ref().is_some_and(|(o, p)| *o == owner && p.as_str() == agent.as_str()) {
            st.default_agent = None;
        }
        Ok(())
    }

    async fn request_default_agent(&self, agent: ObjectPath<'_>, #[zbus(header)] hdr: Header<'_>) -> Result<()> {
        let owner = sender(&hdr)?;
        let mut st = self.ctx.state.lock().await;
        if !st.agents.iter().any(|a| a.owner == owner && a.path.as_str() == agent.as_str()) {
            return Err(BluezError::DoesNotExist("agent not registered".into()));
        }
        st.default_agent = Some((owner, agent.into()));
        Ok(())
    }
}

fn sender(hdr: &Header<'_>) -> Result<OwnedUniqueName> {
    hdr.sender()
        .map(|s| OwnedUniqueName::from(s.to_owned()))
        .ok_or_else(|| BluezError::Failed("message without sender".into()))
}

// ---------------------------------------------------------------------------
// org.bluez.Adapter1 at /org/bluez/hciN

pub struct Adapter {
    ctx: Ctx,
    hci: i32,
}

impl Adapter {
    async fn info(&self) -> AdapterInfo {
        self.ctx.state.lock().await.adapters.get(&self.hci).cloned().unwrap_or_default()
    }
}

#[interface(name = "org.bluez.Adapter1")]
impl Adapter {
    async fn start_discovery(&self) -> Result<()> {
        self.ctx.backend.start_discovery(self.hci).await
    }

    async fn stop_discovery(&self) -> Result<()> {
        self.ctx.backend.stop_discovery(self.hci).await
    }

    async fn remove_device(&self, device: ObjectPath<'_>) -> Result<()> {
        let (hci, addr) = parse_device_path(device.as_str())
            .filter(|(h, _)| *h == self.hci)
            .ok_or_else(|| BluezError::InvalidArguments("not a device of this adapter".into()))?;
        self.ctx.backend.remove_device(hci, addr).await?;
        remove_device_object(&self.ctx, hci, addr).await;
        Ok(())
    }

    /// Accepted and ignored: Floss does BR/EDR inquiry; LE scanning would go
    /// through its GATT scanner (not wired up yet).
    async fn set_discovery_filter(&self, _filter: HashMap<String, Value<'_>>) -> Result<()> {
        Ok(())
    }

    async fn get_discovery_filters(&self) -> Vec<String> {
        vec![]
    }

    #[zbus(property)]
    async fn address(&self) -> String {
        self.info().await.address.map(|a| a.to_string()).unwrap_or_else(|| "00:00:00:00:00:00".into())
    }

    #[zbus(property)]
    async fn address_type(&self) -> String {
        "public".into()
    }

    #[zbus(property)]
    async fn name(&self) -> String {
        self.info().await.name
    }

    /// BlueZ distinguishes Name (system) and Alias (user); Floss only has a
    /// name, so both map to it.
    #[zbus(property)]
    async fn alias(&self) -> String {
        self.info().await.name
    }

    #[zbus(property)]
    async fn set_alias(&self, alias: String) -> zbus::fdo::Result<()> {
        {
            let mut st = self.ctx.state.lock().await;
            if let Some(addr) = st.adapters.get(&self.hci).and_then(|a| a.address) {
                // bluetoothd: an empty alias means "back to the default".
                if alias.is_empty() { st.aliases.remove(&addr) } else { st.aliases.insert(addr, alias.clone()) };
                st.save();
            }
        }
        let name = if alias.is_empty() { self.ctx.state.lock().await.default_alias.clone() } else { alias };
        self.ctx.backend.set_alias(self.hci, &name).await.map_err(fdo)
    }

    #[zbus(property)]
    async fn class(&self) -> u32 {
        self.info().await.class
    }

    #[zbus(property)]
    async fn powered(&self) -> bool {
        self.info().await.powered
    }

    #[zbus(property)]
    async fn set_powered(&self, on: bool) -> zbus::fdo::Result<()> {
        self.ctx.backend.set_powered(self.hci, on).await.map_err(fdo)
    }

    #[zbus(property)]
    async fn power_state(&self) -> String {
        if self.info().await.powered { "on" } else { "off" }.into()
    }

    #[zbus(property)]
    async fn discoverable(&self) -> bool {
        self.info().await.discoverable
    }

    #[zbus(property)]
    async fn set_discoverable(&self, on: bool) -> zbus::fdo::Result<()> {
        let timeout = self.info().await.discoverable_timeout;
        self.ctx.backend.set_discoverable(self.hci, on, timeout).await.map_err(fdo)
    }

    #[zbus(property)]
    async fn discoverable_timeout(&self) -> u32 {
        self.info().await.discoverable_timeout
    }

    #[zbus(property)]
    async fn set_discoverable_timeout(&self, timeout: u32) -> zbus::fdo::Result<()> {
        let mut st = self.ctx.state.lock().await;
        if let Some(a) = st.adapters.get_mut(&self.hci) {
            a.discoverable_timeout = timeout;
        }
        Ok(())
    }

    #[zbus(property)]
    async fn pairable(&self) -> bool {
        *self.ctx.state.lock().await.pairable.get(&self.hci).unwrap_or(&false)
    }

    #[zbus(property)]
    async fn set_pairable(&self, on: bool) -> zbus::fdo::Result<()> {
        self.ctx.state.lock().await.pairable.insert(self.hci, on);
        Ok(())
    }

    #[zbus(property)]
    async fn pairable_timeout(&self) -> u32 {
        0
    }

    #[zbus(property)]
    async fn discovering(&self) -> bool {
        self.info().await.discovering
    }

    #[zbus(property, name = "UUIDs")]
    async fn uuids(&self) -> Vec<String> {
        self.info().await.uuids
    }

    #[zbus(property)]
    async fn roles(&self) -> Vec<String> {
        vec!["central".into(), "peripheral".into()]
    }
}

// ---------------------------------------------------------------------------
// org.bluez.Device1 at /org/bluez/hciN/dev_…

pub struct Device {
    ctx: Ctx,
    hci: i32,
    addr: Address,
}

impl Device {
    async fn info(&self) -> DeviceInfo {
        let st = self.ctx.state.lock().await;
        st.devices.get(&(self.hci, self.addr)).cloned().unwrap_or_else(|| DeviceInfo::new(self.addr))
    }
}

#[interface(name = "org.bluez.Device1")]
impl Device {
    async fn connect(&self) -> Result<()> {
        self.ctx.backend.connect(self.hci, self.addr).await
    }

    async fn disconnect(&self) -> Result<()> {
        self.ctx.backend.disconnect(self.hci, self.addr).await
    }

    /// Floss can only connect all enabled profiles at once.
    async fn connect_profile(&self, _uuid: String) -> Result<()> {
        self.ctx.backend.connect(self.hci, self.addr).await
    }

    async fn disconnect_profile(&self, _uuid: String) -> Result<()> {
        Err(BluezError::NotSupported("Floss has no per-profile disconnect".into()))
    }

    async fn pair(&self) -> Result<()> {
        let rx = {
            let mut st = self.ctx.state.lock().await;
            if st.devices.get(&(self.hci, self.addr)).is_some_and(|d| d.paired) {
                return Err(BluezError::AlreadyExists("already paired".into()));
            }
            let key = (self.hci, self.addr);
            if st.pending_pair.contains_key(&key) {
                return Err(BluezError::InProgress("pairing in progress".into()));
            }
            let (tx, rx) = oneshot::channel();
            st.pending_pair.insert(key, tx);
            rx
        };
        if let Err(e) = self.ctx.backend.pair(self.hci, self.addr).await {
            self.ctx.state.lock().await.pending_pair.remove(&(self.hci, self.addr));
            return Err(e);
        }
        match rx.await {
            Ok(0) => Ok(()),
            Ok(status) => Err(crate::error::from_bt_status(status, "pairing failed")),
            Err(_) => Err(BluezError::AuthenticationCanceled("pairing aborted".into())),
        }
    }

    async fn cancel_pairing(&self) -> Result<()> {
        self.ctx.backend.cancel_pairing(self.hci, self.addr).await
    }

    #[zbus(property)]
    async fn address(&self) -> String {
        self.addr.to_string()
    }

    #[zbus(property)]
    async fn address_type(&self) -> String {
        match self.info().await.address_type {
            AddressType::Public => "public",
            AddressType::Random => "random",
        }
        .into()
    }

    #[zbus(property)]
    async fn name(&self) -> String {
        self.info().await.name.unwrap_or_default()
    }

    #[zbus(property)]
    async fn alias(&self) -> String {
        let d = self.info().await;
        d.alias.or(d.name).filter(|s| !s.is_empty()).unwrap_or_else(|| self.addr.to_string().replace(':', "-"))
    }

    #[zbus(property)]
    async fn set_alias(&self, alias: String) -> zbus::fdo::Result<()> {
        self.ctx.backend.set_device_alias(self.hci, self.addr, &alias).await.map_err(fdo)
    }

    /// Class, Appearance and Icon are left out while unknown, as in
    /// bluetoothd (an error drops the property from GetAll).
    #[zbus(property)]
    async fn class(&self) -> zbus::fdo::Result<u32> {
        self.info().await.class.ok_or_else(|| unknown("Class"))
    }

    #[zbus(property)]
    async fn appearance(&self) -> zbus::fdo::Result<u16> {
        self.info().await.appearance.ok_or_else(|| unknown("Appearance"))
    }

    #[zbus(property)]
    async fn icon(&self) -> zbus::fdo::Result<String> {
        let d = self.info().await;
        d.icon
            .or_else(|| d.class.map(|c| crate::icon::from_class(c).to_string()))
            .ok_or_else(|| unknown("Icon"))
    }

    #[zbus(property)]
    async fn paired(&self) -> bool {
        self.info().await.paired
    }

    #[zbus(property)]
    async fn bonded(&self) -> bool {
        self.info().await.bonded
    }

    #[zbus(property)]
    async fn trusted(&self) -> bool {
        self.ctx.state.lock().await.trusted.contains(&self.addr)
    }

    #[zbus(property)]
    async fn set_trusted(&self, on: bool) -> zbus::fdo::Result<()> {
        let mut st = self.ctx.state.lock().await;
        if on { st.trusted.insert(self.addr) } else { st.trusted.remove(&self.addr) };
        st.save();
        Ok(())
    }

    #[zbus(property)]
    async fn blocked(&self) -> bool {
        self.ctx.state.lock().await.blocked.contains(&self.addr)
    }

    #[zbus(property)]
    async fn set_blocked(&self, on: bool) -> zbus::fdo::Result<()> {
        let mut st = self.ctx.state.lock().await;
        if on { st.blocked.insert(self.addr) } else { st.blocked.remove(&self.addr) };
        st.save();
        Ok(())
    }

    #[zbus(property)]
    async fn legacy_pairing(&self) -> bool {
        false
    }

    #[zbus(property)]
    async fn connected(&self) -> bool {
        self.info().await.connected
    }

    /// Floss resolves services itself before reporting a connection.
    #[zbus(property)]
    async fn services_resolved(&self) -> bool {
        self.info().await.connected
    }

    #[zbus(property, name = "RSSI")]
    async fn rssi(&self) -> i16 {
        self.info().await.rssi.unwrap_or(0)
    }

    #[zbus(property, name = "UUIDs")]
    async fn uuids(&self) -> Vec<String> {
        self.info().await.uuids
    }

    #[zbus(property)]
    async fn adapter(&self) -> OwnedObjectPath {
        ObjectPath::try_from(adapter_path(self.hci)).unwrap().into()
    }
}

// ---------------------------------------------------------------------------
// org.bluez.Battery1, on device objects with a known battery level

pub struct Battery {
    ctx: Ctx,
    hci: i32,
    addr: Address,
}

#[interface(name = "org.bluez.Battery1")]
impl Battery {
    #[zbus(property)]
    async fn percentage(&self) -> u8 {
        let st = self.ctx.state.lock().await;
        st.devices.get(&(self.hci, self.addr)).and_then(|d| d.battery_percentage).unwrap_or(0)
    }

    #[zbus(property)]
    async fn source(&self) -> String {
        "Floss".into()
    }
}

// ---------------------------------------------------------------------------
// Setup and event handling

// ---------------------------------------------------------------------------
// org.freedesktop.DBus.ObjectManager at /

/// Like `zbus::fdo::ObjectManager`, but `GetManagedObjects` lists parents
/// before their children, as bluetoothd does. zbus returns a HashMap in
/// arbitrary order, and bluetoothctl drops a Device1 whose adapter it has not
/// seen yet (`client/main.c: device_added`), so devices went missing.
/// Sorting by path puts every object after its ancestors.
///
/// zbus recognises an object manager by its interface name, so it still
/// emits InterfacesAdded/InterfacesRemoved for everything below us.
pub struct OrderedObjectManager {
    ctx: Ctx,
}

type Props = HashMap<String, OwnedValue>;

/// An object path that sorts by its string (`OwnedObjectPath` is not `Ord`)
/// and goes on the wire as `o`.
#[derive(PartialEq, Eq, PartialOrd, Ord, zbus::zvariant::Type)]
#[zvariant(signature = "o")]
pub struct SortedPath(String);

impl serde::Serialize for SortedPath {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        ObjectPath::try_from(self.0.as_str()).map_err(serde::ser::Error::custom)?.serialize(s)
    }
}

async fn props_of<I: Interface>(os: &ObjectServer, conn: &Connection, path: &str) -> Option<(String, Props)> {
    let iface = os.interface::<_, I>(path).await.ok()?;
    let props = iface.get().await.get_all(os, conn, None, iface.signal_emitter()).await.ok()?;
    Some((I::name().to_string(), props))
}

#[interface(name = "org.freedesktop.DBus.ObjectManager")]
impl OrderedObjectManager {
    async fn get_managed_objects(
        &self,
        #[zbus(object_server)] os: &ObjectServer,
        #[zbus(connection)] conn: &Connection,
    ) -> BTreeMap<SortedPath, HashMap<String, Props>> {
        // Collect keys first: the property getters lock the state themselves.
        let (adapters, devices): (Vec<i32>, Vec<(i32, Address)>) = {
            let st = self.ctx.state.lock().await;
            (st.adapters.keys().copied().collect(), st.devices.keys().copied().collect())
        };
        let mut objects: Vec<(String, Vec<Option<(String, Props)>>)> = vec![(
            "/org/bluez".into(),
            vec![props_of::<AgentManager>(os, conn, "/org/bluez").await],
        )];
        for hci in adapters {
            let path = adapter_path(hci);
            objects.push((path.clone(), vec![props_of::<Adapter>(os, conn, &path).await]));
        }
        for (hci, addr) in devices {
            let path = device_path(hci, &addr);
            let ifaces = vec![
                props_of::<Device>(os, conn, &path).await,
                props_of::<Battery>(os, conn, &path).await,
            ];
            objects.push((path, ifaces));
        }
        objects
            .into_iter()
            .filter_map(|(path, ifaces)| {
                let ifaces: HashMap<_, _> = ifaces.into_iter().flatten().collect();
                (!ifaces.is_empty()).then_some((SortedPath(path), ifaces))
            })
            .collect()
    }
}

pub async fn export_root(ctx: &Ctx) -> zbus::Result<()> {
    let os = ctx.conn.object_server();
    os.at("/", OrderedObjectManager { ctx: ctx.clone() }).await?;
    os.at("/org/bluez", AgentManager { ctx: ctx.clone() }).await?;
    Ok(())
}

async fn remove_device_object(ctx: &Ctx, hci: i32, addr: Address) {
    let path = device_path(hci, &addr);
    let os = ctx.conn.object_server();
    let _ = os.remove::<Battery, _>(path.as_str()).await;
    let _ = os.remove::<Device, _>(path.as_str()).await;
    ctx.state.lock().await.devices.remove(&(hci, addr));
}

/// Applies one backend event to state and object tree.
pub async fn handle_event(ctx: &Ctx, ev: Event) -> zbus::Result<()> {
    debug!("event: {ev:?}");
    let os = ctx.conn.object_server();
    match ev {
        // Floss may report an adapter as enabled before it reports it as
        // present, so either event can come first. Added never overwrites
        // what we already know; Changed for an unknown adapter adds it.
        Event::AdapterAdded(info) => {
            let hci = info.hci;
            ctx.state.lock().await.adapters.entry(hci).or_insert(info);
            os.at(adapter_path(hci), Adapter { ctx: ctx.clone(), hci }).await?;
        }
        Event::AdapterChanged(info) if !ctx.state.lock().await.adapters.contains_key(&info.hci) => {
            let hci = info.hci;
            ctx.state.lock().await.adapters.insert(hci, info);
            os.at(adapter_path(hci), Adapter { ctx: ctx.clone(), hci }).await?;
        }
        Event::AdapterRemoved { hci } => {
            let devs: Vec<Address> = {
                let st = ctx.state.lock().await;
                st.devices.keys().filter(|(h, _)| *h == hci).map(|(_, a)| *a).collect()
            };
            for a in devs {
                remove_device_object(ctx, hci, a).await;
            }
            os.remove::<Adapter, _>(adapter_path(hci)).await?;
            ctx.state.lock().await.adapters.remove(&hci);
        }
        Event::AdapterChanged(mut info) => {
            let hci = info.hci;
            let (old, wanted) = {
                let mut st = ctx.state.lock().await;
                let old = st.adapters.get(&hci).cloned().unwrap_or_default();
                // A powered-off Floss adapter has no btadapterd to ask;
                // bluetoothd still shows address, name and class then.
                if !info.powered {
                    info.address = info.address.or(old.address);
                    if info.name.is_empty() { info.name = old.name.clone(); }
                    if info.class == 0 { info.class = old.class; }
                    if info.uuids.is_empty() { info.uuids = old.uuids.clone(); }
                }
                let wanted = info.address.and_then(|a| st.aliases.get(&a).cloned())
                    .unwrap_or_else(|| st.default_alias.clone());
                st.adapters.insert(hci, info.clone());
                (old, wanted)
            };
            if info.powered && !old.powered && !wanted.is_empty() && info.name != wanted {
                debug!("hci{hci}: setting alias {wanted:?} (Floss says {:?})", info.name);
                if let Err(e) = ctx.backend.set_alias(hci, &wanted).await {
                    warn!("hci{hci}: restoring alias failed: {e:?}");
                }
            }
            let iface = os.interface::<_, Adapter>(adapter_path(hci)).await?;
            let a = iface.get().await;
            let em = iface.signal_emitter();
            if old.address != info.address { a.address_changed(em).await?; }
            if old.name != info.name { a.name_changed(em).await?; a.alias_changed(em).await?; }
            if old.class != info.class { a.class_changed(em).await?; }
            if old.powered != info.powered { a.powered_changed(em).await?; a.power_state_changed(em).await?; }
            if old.discoverable != info.discoverable { a.discoverable_changed(em).await?; }
            if old.discoverable_timeout != info.discoverable_timeout { a.discoverable_timeout_changed(em).await?; }
            if old.discovering != info.discovering { a.discovering_changed(em).await?; }
            if old.uuids != info.uuids { a.u_u_i_ds_changed(em).await?; }
        }
        // A change for a device we do not show is stale (e.g. Floss reports
        // the bond state after RemoveDevice) unless it is in use: incoming
        // connections and pairings create the object, as in bluetoothd.
        Event::DeviceChanged { hci, device }
            if !(device.paired || device.connected)
                && !ctx.state.lock().await.devices.contains_key(&(hci, device.address)) =>
        {
            debug!("ignoring change of unknown device {}", device.address);
        }
        Event::DeviceFound { hci, device } | Event::DeviceChanged { hci, device } => {
            update_device(ctx, hci, device).await?;
        }
        Event::DeviceRemoved { hci, address } => remove_device_object(ctx, hci, address).await,
        Event::BondFinished { hci, address, status } => {
            if let Some(tx) = ctx.state.lock().await.pending_pair.remove(&(hci, address)) {
                let _ = tx.send(status);
            }
        }
        Event::PairingRequest { hci, address, request } => {
            let ctx = ctx.clone();
            // Agents may take long (user interaction): don't block the loop.
            tokio::spawn(async move {
                let reply = ask_agent(&ctx, hci, address, &request).await;
                if let Err(e) = ctx.backend.reply_pairing(hci, address, &request, reply).await {
                    warn!("replying to pairing request failed: {e:?}");
                }
            });
        }
    }
    Ok(())
}

async fn update_device(ctx: &Ctx, hci: i32, device: DeviceInfo) -> zbus::Result<()> {
    let os = ctx.conn.object_server();
    let addr = device.address;
    let path = device_path(hci, &addr);
    let old = ctx.state.lock().await.devices.insert((hci, addr), device.clone());
    match old {
        None => {
            os.at(path.as_str(), Device { ctx: ctx.clone(), hci, addr }).await?;
        }
        Some(old) => {
            let iface = os.interface::<_, Device>(path.as_str()).await?;
            let d = iface.get().await;
            let em = iface.signal_emitter();
            if old.name != device.name { d.name_changed(em).await?; d.alias_changed(em).await?; }
            if old.alias != device.alias { d.alias_changed(em).await?; }
            // Their getters fail while unknown, and so would the signal.
            if old.class != device.class && device.class.is_some() {
                d.class_changed(em).await?;
                d.icon_changed(em).await?;
            }
            if old.appearance != device.appearance && device.appearance.is_some() {
                d.appearance_changed(em).await?;
            }
            if old.paired != device.paired { d.paired_changed(em).await?; }
            if old.bonded != device.bonded { d.bonded_changed(em).await?; }
            if old.connected != device.connected {
                d.connected_changed(em).await?;
                d.services_resolved_changed(em).await?;
            }
            if old.rssi != device.rssi { d.r_s_s_i_changed(em).await?; }
            if old.uuids != device.uuids { d.u_u_i_ds_changed(em).await?; }
            if old.address_type != device.address_type { d.address_type_changed(em).await?; }
        }
    }
    match device.battery_percentage {
        Some(_) => {
            let added = os.at(path.as_str(), Battery { ctx: ctx.clone(), hci, addr }).await?;
            if !added {
                let iface = os.interface::<_, Battery>(path.as_str()).await?;
                iface.get().await.percentage_changed(iface.signal_emitter()).await?;
            }
        }
        None => {
            let _ = os.remove::<Battery, _>(path.as_str()).await;
        }
    }
    Ok(())
}

/// Forwards a pairing request to the default (or most recently registered)
/// BlueZ agent and translates its answer.
async fn ask_agent(ctx: &Ctx, hci: i32, addr: Address, req: &PairingRequest) -> PairingReply {
    let agent = {
        let st = ctx.state.lock().await;
        st.default_agent
            .clone()
            .or_else(|| st.agents.last().map(|a| (a.owner.clone(), a.path.clone())))
    };
    let Some((owner, path)) = agent else {
        // bluetoothd fails every request without an agent ("No agent
        // available for request type ..."), Just Works included: since Linux
        // 6.10 the kernel asks user space to confirm LE SC Just Works, and
        // bluetoothd turns that into RequestAuthorization. Seen in the
        // differential test against bluetoothd 5.87.
        warn!("pairing request without registered agent: {req:?}");
        return PairingReply::Reject;
    };
    let dev = ObjectPath::try_from(device_path(hci, &addr)).unwrap();
    let dest = UniqueName::from(&owner);
    let conn = &ctx.conn;
    let call = |method: &'static str, body: &'static str| {
        debug!("agent {owner}{path}: {method}({body})");
    };
    let iface = Some("org.bluez.Agent1");
    let result: zbus::Result<PairingReply> = async {
        Ok(match req {
            PairingRequest::Confirm { passkey } => {
                call("RequestConfirmation", "o,u");
                conn.call_method(Some(dest.clone()), &path, iface, "RequestConfirmation", &(&dev, *passkey)).await?;
                PairingReply::Confirm(true)
            }
            PairingRequest::Consent => {
                call("RequestAuthorization", "o");
                conn.call_method(Some(dest.clone()), &path, iface, "RequestAuthorization", &(&dev,)).await?;
                PairingReply::Confirm(true)
            }
            PairingRequest::EnterPasskey => {
                call("RequestPasskey", "o");
                let m = conn.call_method(Some(dest.clone()), &path, iface, "RequestPasskey", &(&dev,)).await?;
                PairingReply::Passkey(m.body().deserialize::<u32>()?)
            }
            PairingRequest::DisplayPasskey { passkey } => {
                call("DisplayPasskey", "o,u,q");
                conn.call_method(Some(dest.clone()), &path, iface, "DisplayPasskey", &(&dev, *passkey, 0u16)).await?;
                PairingReply::Confirm(true)
            }
            PairingRequest::EnterPin => {
                call("RequestPinCode", "o");
                let m = conn.call_method(Some(dest.clone()), &path, iface, "RequestPinCode", &(&dev,)).await?;
                PairingReply::Pin(m.body().deserialize::<String>()?)
            }
            PairingRequest::DisplayPin { pin } => {
                call("DisplayPinCode", "o,s");
                conn.call_method(Some(dest.clone()), &path, iface, "DisplayPinCode", &(&dev, pin.as_str())).await?;
                PairingReply::Confirm(true)
            }
        })
    }
    .await;
    result.unwrap_or_else(|e| {
        info!("agent rejected or failed: {e}");
        PairingReply::Reject
    })
}

#[allow(dead_code)]
pub fn emitter_for<'a>(conn: &'a Connection, path: &'a str) -> zbus::Result<SignalEmitter<'a>> {
    SignalEmitter::new(conn, path)
}

#[cfg(test)]
impl State {
    pub fn save_for_test(&self) {
        self.save()
    }
}
