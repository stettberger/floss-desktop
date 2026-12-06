//! The org.bluez object tree.
//!
//! Exports `/org/bluez` (AgentManager1), `/org/bluez/hciN` (Adapter1) and
//! `/org/bluez/hciN/dev_…` (Device1, Battery1, Network1) and keeps them in sync with
//! [`Event`]s from the backend. All property values live in [`State`]; the
//! interface objects only hold their key and read from it.

use crate::address::{adapter_path, device_path, parse_device_path, Address};
use crate::backend::{AdapterInfo, AddressType, Backend, DeviceInfo, Event, PairingReply, PairingRequest, PanState};
use crate::error::{BluezError, Result};
use log::{debug, info, warn};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;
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
    /// Callers of Device1.Connect waiting for the link (Floss status, 0 = up).
    pending_connect: HashMap<(i32, Address), Vec<oneshot::Sender<u32>>>,
    /// D-Bus clients that called StartDiscovery, per adapter. bluetoothd
    /// keeps discovering while one is left and stops when the last leaves.
    pub discovery_clients: BTreeMap<i32, BTreeSet<OwnedUniqueName>>,
    /// Overrides for tests; None means the defaults below.
    pub pair_timeout: Option<Duration>,
    pub connect_timeout: Option<Duration>,
    /// GATT client objects of remote devices.
    pub gatt: crate::gatt::ClientState,
    /// Applications registered through GattManager1.
    pub gatt_server: crate::gatt_server::ServerState,
    /// Advertisements registered through LEAdvertisingManager1.
    pub adv: crate::advertising::AdvState,
    /// PAN connections by device (Floss: one adapter at a time).
    pub pan: BTreeMap<Address, PanState>,
    /// Callers of Network1.Connect/Disconnect waiting for the outcome.
    /// Every state change goes to each until it drops its receiver.
    pending_pan: HashMap<Address, Vec<tokio::sync::mpsc::UnboundedSender<PanState>>>,
    /// Profiles registered through ProfileManager1.
    pub profiles: crate::profile::ProfileState,
    /// Phones connected through hands-free (Telephony1).
    pub telephony: crate::telephony::TelephonyState,
}

/// Floss does not always report the end of a failed pairing (seen: timeout
/// in WAIT_LOCAL_IOCAPS without a bond state change).
const PAIR_TIMEOUT: Duration = Duration::from_secs(90);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(45);

impl State {
    /// Pairable as bluetoothd shows it: set explicitly, or on while an agent
    /// is registered (seen in the differential test).
    pub fn pairable_of(&self, hci: i32) -> bool {
        self.pairable.get(&hci).copied().unwrap_or(!self.agents.is_empty())
    }

    /// Discovering as bluetoothd shows it: Floss discovers, or a client wants
    /// it (Floss ends discovery by itself; the shim restarts it).
    pub fn discovering_of(&self, hci: i32) -> bool {
        self.adapters.get(&hci).is_some_and(|a| a.discovering)
            || self.discovery_clients.get(&hci).is_some_and(|c| !c.is_empty())
    }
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
        Self::load_with_bluez(path, std::path::Path::new("/var/lib/bluetooth"))
    }

    /// Like `load`; without a state file yet, takes Trusted/Blocked from
    /// BlueZ' device files (`<bluez>/<adapter>/<device>/info`, [General]).
    pub fn load_with_bluez(path: std::path::PathBuf, bluez: &std::path::Path) -> State {
        let mut st = State { persist: Some(path.clone()), ..Default::default() };
        if !path.exists() {
            st.import_bluez(bluez);
            if !st.trusted.is_empty() || !st.blocked.is_empty() {
                info!("imported {} trusted, {} blocked devices from BlueZ", st.trusted.len(), st.blocked.len());
                st.save();
            }
        }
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

    fn import_bluez(&mut self, dir: &std::path::Path) {
        let Ok(adapters) = std::fs::read_dir(dir) else { return };
        for adapter in adapters.flatten() {
            let Ok(devices) = std::fs::read_dir(adapter.path()) else { continue };
            for dev in devices.flatten() {
                let Some(addr) = dev.file_name().to_str().and_then(|n| n.parse::<Address>().ok()) else { continue };
                let Ok(text) = std::fs::read_to_string(dev.path().join("info")) else { continue };
                let mut general = false;
                for line in text.lines().map(str::trim) {
                    if line.starts_with('[') {
                        general = line == "[General]";
                    } else if general && line == "Trusted=true" {
                        self.trusted.insert(addr);
                    } else if general && line == "Blocked=true" {
                        self.blocked.insert(addr);
                    }
                }
            }
        }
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

pub(crate) fn unknown(prop: &str) -> zbus::fdo::Error {
    zbus::fdo::Error::InvalidArgs(format!("No such property '{prop}'"))
}

pub(crate) fn fdo(e: BluezError) -> zbus::fdo::Error {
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
        let first = st.agents.is_empty();
        st.agents.push(Agent { owner, path: agent.into(), capability });
        drop(st);
        if first {
            sync_pairable(&self.ctx).await;
        }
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
        let last = st.agents.is_empty();
        drop(st);
        if last {
            sync_pairable(&self.ctx).await;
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

pub(crate) fn sender(hdr: &Header<'_>) -> Result<OwnedUniqueName> {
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
    async fn start_discovery(&self, #[zbus(header)] hdr: Header<'_>) -> Result<()> {
        let client = sender(&hdr)?;
        let (first, before) = {
            let mut st = self.ctx.state.lock().await;
            let before = st.discovering_of(self.hci);
            let clients = st.discovery_clients.entry(self.hci).or_default();
            if clients.contains(&client) {
                return Err(BluezError::InProgress("discovery already started".into()));
            }
            let first = clients.is_empty();
            clients.insert(client.clone());
            (first, before)
        };
        if first {
            if let Err(e) = self.ctx.backend.start_discovery(self.hci).await {
                if let Some(c) = self.ctx.state.lock().await.discovery_clients.get_mut(&self.hci) {
                    c.remove(&client);
                }
                return Err(e);
            }
        }
        emit_discovering(&self.ctx, self.hci, before).await;
        Ok(())
    }

    async fn stop_discovery(&self, #[zbus(header)] hdr: Header<'_>) -> Result<()> {
        let client = sender(&hdr)?;
        let (last, before) = {
            let mut st = self.ctx.state.lock().await;
            let before = st.discovering_of(self.hci);
            let clients = st.discovery_clients.entry(self.hci).or_default();
            if !clients.remove(&client) {
                return Err(BluezError::Failed("No discovery started".into()));
            }
            (clients.is_empty(), before)
        };
        if last {
            // Floss may have ended it already.
            let _ = self.ctx.backend.stop_discovery(self.hci).await;
        }
        emit_discovering(&self.ctx, self.hci, before).await;
        Ok(())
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
        self.ctx.state.lock().await.pairable_of(self.hci)
    }

    #[zbus(property)]
    async fn set_pairable(&self, on: bool) -> zbus::fdo::Result<()> {
        self.ctx.state.lock().await.pairable.insert(self.hci, on);
        if let Err(e) = self.ctx.backend.set_accept_incoming(self.hci, on).await {
            debug!("hci{}: accept incoming pairing: {e:?}", self.hci);
        }
        Ok(())
    }

    #[zbus(property)]
    async fn pairable_timeout(&self) -> u32 {
        0
    }

    #[zbus(property)]
    async fn discovering(&self) -> bool {
        self.ctx.state.lock().await.discovering_of(self.hci)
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

    async fn needs_pairing(&self) -> bool {
        needs_pairing(&self.ctx, self.hci, self.addr).await
    }

    async fn pair_and_wait(&self) -> Result<()> {
        pair_and_wait(&self.ctx, self.hci, self.addr).await
    }
}

/// BR/EDR (it has a class of device), not paired, no link.
async fn needs_pairing(ctx: &Ctx, hci: i32, addr: Address) -> bool {
    let st = ctx.state.lock().await;
    st.devices.get(&(hci, addr)).is_some_and(|d| !d.paired && !d.connected && d.class.is_some())
}

/// Starts a bond and waits for Floss to finish it.
async fn pair_and_wait(ctx: &Ctx, hci: i32, addr: Address) -> Result<()> {
    let rx = {
        let mut st = ctx.state.lock().await;
        let key = (hci, addr);
        if st.pending_pair.contains_key(&key) {
            return Err(BluezError::InProgress("pairing in progress".into()));
        }
        let (tx, rx) = oneshot::channel();
        st.pending_pair.insert(key, tx);
        rx
    };
    if let Err(e) = ctx.backend.pair(hci, addr).await {
        ctx.state.lock().await.pending_pair.remove(&(hci, addr));
        return Err(e);
    }
    let timeout = ctx.state.lock().await.pair_timeout.unwrap_or(PAIR_TIMEOUT);
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(0)) => Ok(()),
        Ok(Ok(status)) => Err(crate::error::from_bt_status(status, "pairing failed")),
        Ok(Err(_)) => Err(BluezError::AuthenticationCanceled("pairing aborted".into())),
        Err(_) => {
            warn!("pairing with {addr} got no result from Floss, cancelling");
            ctx.state.lock().await.pending_pair.remove(&(hci, addr));
            let _ = ctx.backend.cancel_pairing(hci, addr).await;
            Err(BluezError::AuthenticationTimeout("pairing timed out".into()))
        }
    }
}

#[interface(name = "org.bluez.Device1")]
impl Device {
    /// Returns once the link is up or failed, like bluetoothd. An unpaired
    /// BR/EDR device is paired first: bluetoothd gets there because the
    /// remote asks for authentication while profiles connect, but Floss'
    /// ConnectAllEnabledProfiles does nothing for a device without a bond.
    async fn connect(&self) -> Result<()> {
        // LE: bluetoothd connects GATT (and nothing else).
        if crate::gatt::wants_gatt_connect(&self.ctx, self.hci, self.addr).await {
            return crate::gatt::connect(&self.ctx, self.hci, self.addr).await;
        }
        if self.needs_pairing().await {
            self.pair_and_wait().await?;
        }
        connect_and_wait(&self.ctx, self.hci, self.addr).await
    }

    async fn disconnect(&self) -> Result<()> {
        // Our GATT client may be what keeps an LE link up.
        let gatt = crate::gatt::disconnect(&self.ctx, self.hci, self.addr).await;
        match self.ctx.backend.disconnect(self.hci, self.addr).await {
            Err(e) if !gatt => Err(e),
            _ => Ok(()),
        }
    }

    /// A profile registered through ProfileManager1 connects on its own;
    /// otherwise Floss can only connect all enabled profiles at once.
    async fn connect_profile(&self, uuid: String) -> Result<()> {
        if self.needs_pairing().await {
            self.pair_and_wait().await?;
        }
        if let Some(r) = crate::profile::connect(&self.ctx, self.hci, self.addr, &uuid).await {
            return r;
        }
        connect_and_wait(&self.ctx, self.hci, self.addr).await
    }

    async fn disconnect_profile(&self, uuid: String) -> Result<()> {
        if let Some(r) = crate::profile::disconnect(&self.ctx, self.hci, self.addr, &uuid).await {
            return r;
        }
        Err(BluezError::NotSupported("Floss has no per-profile disconnect".into()))
    }

    async fn pair(&self) -> Result<()> {
        if self.ctx.state.lock().await.devices.get(&(self.hci, self.addr)).is_some_and(|d| d.paired) {
            return Err(BluezError::AlreadyExists("already paired".into()));
        }
        self.pair_and_wait().await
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

    /// LE: our GATT discovery is done. BR/EDR: Floss resolves services
    /// itself before reporting a connection.
    #[zbus(property)]
    async fn services_resolved(&self) -> bool {
        let info = self.info().await;
        let le = crate::gatt::is_le(info.device_type, info.class);
        crate::gatt::services_resolved(&self.ctx, self.hci, self.addr, info.connected, le).await
    }

    /// Absent unless the device was seen recently, as in bluetoothd.
    #[zbus(property, name = "RSSI")]
    async fn rssi(&self) -> zbus::fdo::Result<i16> {
        self.info().await.rssi.ok_or_else(|| unknown("RSSI"))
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
// org.bluez.Network1 on devices that offer a network access point

pub const NAP_UUID: &str = "00001116-0000-1000-8000-00805f9b34fb";
const PAN_CONNECT_TIMEOUT: Duration = Duration::from_secs(45);
const PAN_DISCONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether bluetoothd would export Network1 for these UUIDs. Only NAP is
/// served: Floss' btif knows no group ad-hoc network (GN), and PANU as the
/// remote role makes no sense for a desktop.
fn offers_nap(uuids: &[String]) -> bool {
    uuids.iter().any(|u| u.eq_ignore_ascii_case(NAP_UUID))
}

/// Network1.Connect's argument: "nap", or the NAP UUID in full or short form.
fn is_nap(role: &str) -> bool {
    let r = role.to_ascii_lowercase();
    r == "nap" || r == NAP_UUID || r == "1116" || r == "0x1116"
}

pub struct Network {
    ctx: Ctx,
    addr: Address,
}

impl Network {
    /// This device's PAN state changes from now on.
    async fn subscribe(&self) -> tokio::sync::mpsc::UnboundedReceiver<PanState> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.ctx.state.lock().await.pending_pan.entry(self.addr).or_default().push(tx);
        rx
    }

    /// Waits for a state `done` accepts, at most `timeout`.
    async fn wait_pan(
        &self,
        mut rx: tokio::sync::mpsc::UnboundedReceiver<PanState>,
        timeout: Duration,
        done: impl Fn(&PanState) -> bool,
    ) -> Option<PanState> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(state)) if done(&state) => return Some(state),
                Ok(Some(_)) => continue,
                Ok(None) | Err(_) => return None,
            }
        }
    }
}

#[interface(name = "org.bluez.Network1")]
impl Network {
    /// Connects as PAN user to the device's NAP and returns the network
    /// interface, like bluetoothd (which returns `bnep0`; Floss' is `bt-pan`).
    async fn connect(&self, uuid: String, #[zbus(header)] hdr: Header<'_>) -> Result<String> {
        if !is_nap(&uuid) {
            return Err(BluezError::NotSupported(format!("only nap is supported, not {uuid:?}")));
        }
        let hci = parse_device_path(hdr.path().map(|p| p.as_str()).unwrap_or_default())
            .map(|(h, _)| h)
            .unwrap_or(0);
        match self.ctx.state.lock().await.pan.get(&self.addr) {
            Some(PanState::Connected(_)) => return Err(BluezError::AlreadyConnected("already connected".into())),
            Some(PanState::Connecting | PanState::Disconnecting) => {
                return Err(BluezError::InProgress("in progress".into()))
            }
            _ => {}
        }
        if needs_pairing(&self.ctx, hci, self.addr).await {
            pair_and_wait(&self.ctx, hci, self.addr).await?;
        }
        // Subscribe before asking, so a fast answer is not lost.
        let rx = self.subscribe().await;
        self.ctx.backend.pan_connect(self.addr).await?;
        let done = |s: &PanState| matches!(s, PanState::Connected(_) | PanState::Disconnected { .. });
        match self.wait_pan(rx, PAN_CONNECT_TIMEOUT, done).await {
            Some(PanState::Connected(iface)) => {
                info!("{}: PAN up on {iface}", self.addr);
                Ok(iface)
            }
            Some(PanState::Disconnected { status }) => {
                Err(BluezError::Failed(format!("Input/output error (Floss status {status})")))
            }
            _ => {
                warn!("{}: PAN connect got no answer, closing", self.addr);
                let _ = self.ctx.backend.pan_disconnect(self.addr).await;
                Err(BluezError::Failed("Connection timed out".into()))
            }
        }
    }

    async fn disconnect(&self) -> Result<()> {
        if !matches!(self.ctx.state.lock().await.pan.get(&self.addr), Some(PanState::Connected(_) | PanState::Connecting)) {
            return Err(BluezError::NotConnected("not connected".into()));
        }
        let rx = self.subscribe().await;
        self.ctx.backend.pan_disconnect(self.addr).await?;
        let done = |s: &PanState| matches!(s, PanState::Disconnected { .. });
        if self.wait_pan(rx, PAN_DISCONNECT_TIMEOUT, done).await.is_none() {
            warn!("{}: PAN disconnect not confirmed", self.addr);
        }
        Ok(())
    }

    #[zbus(property)]
    async fn connected(&self) -> bool {
        matches!(self.ctx.state.lock().await.pan.get(&self.addr), Some(PanState::Connected(_)))
    }

    /// Only while connected, as in bluetoothd.
    #[zbus(property)]
    async fn interface(&self) -> zbus::fdo::Result<String> {
        match self.ctx.state.lock().await.pan.get(&self.addr) {
            Some(PanState::Connected(iface)) => Ok(iface.clone()),
            _ => Err(unknown("Interface")),
        }
    }

    #[zbus(property, name = "UUID")]
    async fn uuid(&self) -> zbus::fdo::Result<String> {
        match self.ctx.state.lock().await.pan.get(&self.addr) {
            Some(PanState::Connected(_)) => Ok(NAP_UUID.into()),
            _ => Err(unknown("UUID")),
        }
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

pub(crate) async fn props_of<I: Interface>(os: &ObjectServer, conn: &Connection, path: &str) -> Option<(String, Props)> {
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
    ) -> BTreeMap<SortedPath, BTreeMap<String, Props>> {
        // Interfaces sorted, so Adapter1 comes before LEAdvertisingManager1
        // as in bluetoothd: bluetoothctl crashes on the other order.
        // Collect keys first: the property getters lock the state themselves.
        let (adapters, devices): (Vec<i32>, Vec<(i32, Address)>) = {
            let st = self.ctx.state.lock().await;
            (st.adapters.keys().copied().collect(), st.devices.keys().copied().collect())
        };
        // Per path its interfaces, None where one is missing.
        type Interfaces = Vec<Option<(String, Props)>>;
        let mut objects: Vec<(String, Interfaces)> = vec![(
            "/org/bluez".into(),
            vec![
                props_of::<AgentManager>(os, conn, "/org/bluez").await,
                props_of::<crate::profile::ProfileManager>(os, conn, "/org/bluez").await,
            ],
        )];
        for hci in adapters {
            let path = adapter_path(hci);
            objects.push((
                path.clone(),
                vec![
                    props_of::<Adapter>(os, conn, &path).await,
                    props_of::<crate::advertising::AdvertisingManager>(os, conn, &path).await,
                    props_of::<crate::gatt_server::GattManager>(os, conn, &path).await,
                ],
            ));
        }
        for (hci, addr) in devices {
            let path = device_path(hci, &addr);
            let ifaces = vec![
                props_of::<Device>(os, conn, &path).await,
                props_of::<Battery>(os, conn, &path).await,
                props_of::<Network>(os, conn, &path).await,
            ];
            objects.push((path, ifaces));
        }
        for path in crate::telephony::exported(&self.ctx).await {
            let ifaces = crate::telephony::props_at(os, conn, &path).await;
            objects.push((path, ifaces));
        }
        for path in crate::gatt::exported(&self.ctx).await {
            let ifaces = crate::gatt::props_at(os, conn, &path).await;
            objects.push((path, ifaces));
        }
        objects
            .into_iter()
            .filter_map(|(path, ifaces)| {
                let ifaces: BTreeMap<_, _> = ifaces.into_iter().flatten().collect();
                (!ifaces.is_empty()).then_some((SortedPath(path), ifaces))
            })
            .collect()
    }
}

pub async fn export_root(ctx: &Ctx) -> zbus::Result<()> {
    let os = ctx.conn.object_server();
    os.at("/", OrderedObjectManager { ctx: ctx.clone() }).await?;
    os.at("/org/bluez", AgentManager { ctx: ctx.clone() }).await?;
    os.at("/org/bluez", crate::profile::ProfileManager { ctx: ctx.clone() }).await?;

    // Agents and discovery sessions end with their D-Bus client.
    let dbus = zbus::fdo::DBusProxy::new(&ctx.conn).await?;
    let mut changes = dbus.receive_name_owner_changed().await?;
    let ctx = ctx.clone();
    tokio::spawn(async move {
        use futures_util::StreamExt;
        while let Some(sig) = changes.next().await {
            let Ok(args) = sig.args() else { continue };
            if args.new_owner().is_none() {
                if let zbus::names::BusName::Unique(name) = args.name() {
                    client_gone(&ctx, &OwnedUniqueName::from(name.to_owned())).await;
                }
            }
        }
    });
    Ok(())
}

/// A D-Bus client left: drop its agents and discovery sessions.
pub async fn client_gone(ctx: &Ctx, name: &OwnedUniqueName) {
    let (agents_gone, stop, befores) = {
        let mut st = ctx.state.lock().await;
        let had_agents = !st.agents.is_empty();
        st.agents.retain(|a| a.owner != *name);
        if st.default_agent.as_ref().is_some_and(|(o, _)| o == name) {
            st.default_agent = None;
        }
        let mut stop = vec![];
        let mut befores = vec![];
        let hcis: Vec<i32> = st.discovery_clients.keys().copied().collect();
        for hci in hcis {
            let before = st.discovering_of(hci);
            let clients = st.discovery_clients.get_mut(&hci).unwrap();
            if clients.remove(name) {
                befores.push((hci, before));
                if clients.is_empty() {
                    stop.push(hci);
                }
            }
        }
        (had_agents && st.agents.is_empty(), stop, befores)
    };
    for hci in stop {
        debug!("hci{hci}: last discovery client {name} left, stopping");
        let _ = ctx.backend.stop_discovery(hci).await;
    }
    for (hci, before) in befores {
        emit_discovering(ctx, hci, before).await;
    }
    if agents_gone {
        sync_pairable(ctx).await;
    }
    crate::gatt::client_gone(ctx, name).await;
    crate::gatt_server::client_gone(ctx, name).await;
    crate::advertising::client_gone(ctx, name).await;
    crate::profile::client_gone(ctx, name).await;
}

/// Tells Floss whether to accept incoming pairing and announces Pairable,
/// for every adapter whose Pairable was not set explicitly.
async fn sync_pairable(ctx: &Ctx) {
    let todo: Vec<(i32, bool)> = {
        let st = ctx.state.lock().await;
        st.adapters.keys().filter(|h| !st.pairable.contains_key(h)).map(|h| (*h, st.pairable_of(*h))).collect()
    };
    for (hci, on) in todo {
        if let Err(e) = ctx.backend.set_accept_incoming(hci, on).await {
            debug!("hci{hci}: accept incoming pairing: {e:?}");
        }
        if let Ok(iface) = ctx.conn.object_server().interface::<_, Adapter>(adapter_path(hci)).await {
            let _ = iface.get().await.pairable_changed(iface.signal_emitter()).await;
        }
    }
}

async fn emit_discovering(ctx: &Ctx, hci: i32, before: bool) {
    if ctx.state.lock().await.discovering_of(hci) == before {
        return;
    }
    if let Ok(iface) = ctx.conn.object_server().interface::<_, Adapter>(adapter_path(hci)).await {
        let _ = iface.get().await.discovering_changed(iface.signal_emitter()).await;
    }
}

async fn connect_and_wait(ctx: &Ctx, hci: i32, addr: Address) -> Result<()> {
    let rx = {
        let mut st = ctx.state.lock().await;
        if st.devices.get(&(hci, addr)).is_some_and(|d| d.connected) {
            // A link without profiles (left over from pairing or SDP):
            // bluetoothd connects the missing profiles here. The shim does
            // not see profile states, so it lets Floss connect all enabled
            // ones; Floss skips those already connected.
            drop(st);
            return ctx.backend.connect(hci, addr).await;
        }
        let (tx, rx) = oneshot::channel();
        st.pending_connect.entry((hci, addr)).or_default().push(tx);
        rx
    };
    if let Err(e) = ctx.backend.connect(hci, addr).await {
        ctx.state.lock().await.pending_connect.remove(&(hci, addr));
        return Err(e);
    }
    let timeout = ctx.state.lock().await.connect_timeout.unwrap_or(CONNECT_TIMEOUT);
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(0)) => Ok(()),
        // bluetoothd's reasons (src/error.h), as clients match on them.
        Ok(Ok(15)) => Err(BluezError::Failed("br-connection-page-timeout".into())),
        Ok(Ok(s)) => Err(BluezError::Failed(format!("br-connection-unknown (Floss status {s})"))),
        Ok(Err(_)) | Err(_) => {
            ctx.state.lock().await.pending_connect.remove(&(hci, addr));
            Err(BluezError::Failed("br-connection-timeout".into()))
        }
    }
}

async fn remove_device_object(ctx: &Ctx, hci: i32, addr: Address) {
    let path = device_path(hci, &addr);
    let os = ctx.conn.object_server();
    crate::gatt::drop_device(ctx, hci, addr).await;
    let _ = os.remove::<Battery, _>(path.as_str()).await;
    let _ = os.remove::<Network, _>(path.as_str()).await;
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
            export_adapter(ctx, hci).await?;
        }
        Event::AdapterChanged(info) if !ctx.state.lock().await.adapters.contains_key(&info.hci) => {
            let hci = info.hci;
            ctx.state.lock().await.adapters.insert(hci, info);
            export_adapter(ctx, hci).await?;
        }
        Event::AdapterRemoved { hci } => {
            let devs: Vec<Address> = {
                let st = ctx.state.lock().await;
                st.devices.keys().filter(|(h, _)| *h == hci).map(|(_, a)| *a).collect()
            };
            for a in devs {
                remove_device_object(ctx, hci, a).await;
            }
            let _ = os.remove::<crate::advertising::AdvertisingManager, _>(adapter_path(hci)).await;
            let _ = os.remove::<crate::gatt_server::GattManager, _>(adapter_path(hci)).await;
            os.remove::<Adapter, _>(adapter_path(hci)).await?;
            ctx.state.lock().await.adapters.remove(&hci);
            crate::profile::adapter_down(ctx, hci).await;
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
            let powered_on = info.powered && !old.powered;
            if powered_on && !wanted.is_empty() && info.name != wanted {
                debug!("hci{hci}: setting alias {wanted:?} (Floss says {:?})", info.name);
                match ctx.backend.set_alias(hci, &wanted).await {
                    // Show it at once; Floss confirms with a name change.
                    Ok(()) => {
                        info.name = wanted.clone();
                        if let Some(a) = ctx.state.lock().await.adapters.get_mut(&hci) {
                            a.name = wanted.clone();
                        }
                    }
                    Err(e) => warn!("hci{hci}: restoring alias failed: {e:?}"),
                }
            }
            if old.powered && !info.powered {
                crate::profile::adapter_down(ctx, hci).await;
            }
            if powered_on {
                crate::profile::adapter_up(ctx, hci).await;
                let on = ctx.state.lock().await.pairable_of(hci);
                if let Err(e) = ctx.backend.set_accept_incoming(hci, on).await {
                    debug!("hci{hci}: accept incoming pairing: {e:?}");
                }
            }
            // Floss ends discovery by itself; bluetoothd keeps it up while
            // a client wants it.
            let wanted_discovery = ctx.state.lock().await.discovery_clients.get(&hci).is_some_and(|c| !c.is_empty());
            if old.discovering && !info.discovering && info.powered && wanted_discovery {
                debug!("hci{hci}: Floss ended discovery, clients remain: restarting");
                if let Err(e) = ctx.backend.start_discovery(hci).await {
                    warn!("hci{hci}: restarting discovery: {e:?}");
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
            let clients = {
                let mut st = ctx.state.lock().await;
                // Powering off ends all discovery sessions, as in bluetoothd.
                if !info.powered { st.discovery_clients.remove(&hci); }
                st.discovery_clients.get(&hci).is_some_and(|c| !c.is_empty())
            };
            if (old.discovering || clients) != (info.discovering || clients) || (!info.powered && old.discovering) {
                a.discovering_changed(em).await?;
            }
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
        Event::ConnectionFailed { hci, address, status } => {
            for tx in ctx.state.lock().await.pending_connect.remove(&(hci, address)).unwrap_or_default() {
                let _ = tx.send(status.max(1));
            }
        }
        Event::BondFinished { hci, address, status } => {
            if let Some(tx) = ctx.state.lock().await.pending_pair.remove(&(hci, address)) {
                let _ = tx.send(status);
            }
        }
        Event::Pan { address, state } => update_pan(ctx, address, state).await?,
        Event::Hf { address, event } => crate::telephony::handle(ctx, address, event).await?,
        Event::SocketIncoming { hci, listener, address, fd } => {
            crate::profile::incoming(ctx, hci, listener, address, fd).await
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
        ev @ (Event::GattConnection { .. }
        | Event::GattServices { .. }
        | Event::GattNotification { .. }
        | Event::GattMtu { .. }) => crate::gatt::handle_event(ctx, ev).await?,
        ev @ (Event::GattServerRequest { .. } | Event::GattServerConnection { .. } | Event::GattServerMtu { .. }) => {
            crate::gatt_server::handle_event(ctx, ev).await
        }
        Event::AdvertisingStopped { hci, id } => crate::advertising::stopped(ctx, hci, id).await,
    }
    Ok(())
}

/// Adapter1 plus the managers BlueZ puts on every adapter.
async fn export_adapter(ctx: &Ctx, hci: i32) -> zbus::Result<()> {
    let os = ctx.conn.object_server();
    os.at(adapter_path(hci), Adapter { ctx: ctx.clone(), hci }).await?;
    os.at(adapter_path(hci), crate::advertising::AdvertisingManager::new(ctx.clone(), hci)).await?;
    os.at(adapter_path(hci), crate::gatt_server::GattManager::new(ctx.clone(), hci)).await?;
    Ok(())
}

async fn update_device(ctx: &Ctx, hci: i32, device: DeviceInfo) -> zbus::Result<()> {
    let os = ctx.conn.object_server();
    let addr = device.address;
    let path = device_path(hci, &addr);
    let old = {
        let mut st = ctx.state.lock().await;
        if device.connected {
            for tx in st.pending_connect.remove(&(hci, addr)).unwrap_or_default() {
                let _ = tx.send(0);
            }
        }
        st.devices.insert((hci, addr), device.clone())
    };
    let link_changed = old.as_ref().map(|o| o.connected) != Some(device.connected)
        && (device.connected || old.is_some());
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
            if old.rssi != device.rssi && device.rssi.is_some() { d.r_s_s_i_changed(em).await?; }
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
    if link_changed {
        let le = crate::gatt::is_le(device.device_type, device.class);
        let ctx = ctx.clone();
        // Attaching talks to the stack; don't hold up the event loop.
        tokio::spawn(async move { crate::gatt::link_changed(&ctx, hci, addr, device.connected, le).await });
    }
    let pan_up = ctx.state.lock().await.pan.contains_key(&addr);
    if offers_nap(&device.uuids) {
        os.at(path.as_str(), Network { ctx: ctx.clone(), addr }).await?;
    } else if !pan_up {
        let _ = os.remove::<Network, _>(path.as_str()).await;
    }
    Ok(())
}

async fn update_pan(ctx: &Ctx, addr: Address, state: PanState) -> zbus::Result<()> {
    let (was_up, now_up, paths) = {
        let mut st = ctx.state.lock().await;
        let was_up = matches!(st.pan.get(&addr), Some(PanState::Connected(_)));
        let now_up = matches!(state, PanState::Connected(_));
        if matches!(state, PanState::Disconnected { .. }) {
            st.pan.remove(&addr);
        } else {
            st.pan.insert(addr, state.clone());
        }
        if let Some(waiters) = st.pending_pan.get_mut(&addr) {
            waiters.retain(|tx| tx.send(state.clone()).is_ok());
            if waiters.is_empty() {
                st.pending_pan.remove(&addr);
            }
        }
        let paths: Vec<String> =
            st.devices.keys().filter(|(_, a)| *a == addr).map(|(h, a)| device_path(*h, a)).collect();
        (was_up, now_up, paths)
    };
    debug!("{addr}: PAN {state:?}");
    if was_up == now_up {
        return Ok(());
    }
    let os = ctx.conn.object_server();
    for path in paths {
        let Ok(iface) = os.interface::<_, Network>(path.as_str()).await else { continue };
        let n = iface.get().await;
        let em = iface.signal_emitter();
        if now_up {
            n.interface_changed(em).await?;
            n.u_u_i_d_changed(em).await?;
        }
        n.connected_changed(em).await?;
    }
    Ok(())
}

/// The shim stops: tell every agent through Release, as bluetoothd does on
/// exit. blueman-applet frees its agent object only on Release, and without
/// it cannot export the object again when org.bluez comes back.
pub async fn release_agents(ctx: &Ctx) {
    let agents = std::mem::take(&mut ctx.state.lock().await.agents);
    for a in agents {
        send_no_reply(ctx, &a.owner, &a.path, "org.bluez.Agent1", "Release").await;
    }
}

/// A method call without arguments whose answer nobody waits for.
pub async fn send_no_reply(ctx: &Ctx, owner: &OwnedUniqueName, path: &OwnedObjectPath, iface: &str, member: &str) {
    let msg = zbus::message::Message::method_call(path.as_str(), member)
        .and_then(|b| b.destination(UniqueName::from(owner)))
        .and_then(|b| b.interface(iface))
        .map(|b| b.with_flags(zbus::message::Flags::NoReplyExpected))
        .and_then(|b| b?.build(&()));
    let r = match msg {
        Ok(m) => ctx.conn.send(&m).await,
        Err(e) => Err(e),
    };
    if let Err(e) = r {
        debug!("{member} to {owner}{path}: {e}");
    }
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
