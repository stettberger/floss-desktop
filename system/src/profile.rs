//! org.bluez.ProfileManager1 at /org/bluez: RFCOMM services for other
//! programs (serial port tools, KDE Connect through QtBluetooth, ...).
//!
//! As in bluetoothd, a client registers a Profile1 object with a UUID:
//! - server role (default): the shim opens an RFCOMM listener with an SDP
//!   record on every powered adapter; each incoming connection goes to the
//!   profile's NewConnection(device, fd, {}).
//! - client role (default): Device1.ConnectProfile(uuid) connects to the
//!   service on the device (Floss finds the channel through SDP) and hands
//!   the socket to NewConnection; DisconnectProfile asks the profile through
//!   RequestDisconnection.
//!
//! Floss' sockets carry the RFCOMM payload over a Unix socket; that is the
//! fd the profile gets, where bluetoothd passes a kernel RFCOMM socket.
//! L2CAP-only profiles (a PSM without a channel) are not offered.

use crate::address::Address;
use crate::backend::{Listen, SocketFd};
use crate::error::{BluezError, Result};
use crate::address::device_path;
use crate::tree::Ctx;
use log::{debug, info, warn};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use zbus::message::Header;
use zbus::names::{OwnedUniqueName, UniqueName};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::interface;

const IFACE: &str = "org.bluez.Profile1";

#[derive(Clone, Debug)]
pub struct Profile {
    pub owner: OwnedUniqueName,
    pub path: OwnedObjectPath,
    /// The profile's UUID (lower case, 128-bit); ConnectProfile names it.
    pub uuid: String,
    /// The service class in the SDP record; `Service`, else `uuid`.
    pub service: String,
    pub name: String,
    pub server: bool,
    pub client: bool,
    pub channel: Option<u16>,
    pub secure: bool,
    /// Listener id per adapter.
    pub listeners: BTreeMap<i32, u64>,
    /// Devices with a connection handed to this profile.
    pub connected: BTreeSet<(i32, Address)>,
}

#[derive(Default)]
pub struct ProfileState {
    pub profiles: Vec<Profile>,
}

/// Names bluetoothd accepts in place of a UUID (lib/uuid.c, bt_name2string).
const NAMES: &[(&str, u16)] = &[
    ("spp", 0x1101),
    ("dun", 0x1103),
    ("opp", 0x1105),
    ("ftp", 0x1106),
    ("hsp-hs", 0x1108),
    ("hsp-ag", 0x1112),
    ("hfp-hf", 0x111e),
    ("hfp-ag", 0x111f),
    ("pbap-pse", 0x112f),
    ("map-mse", 0x1132),
    ("map-mns", 0x1133),
];

/// A UUID in BlueZ' form (lower case, 128-bit) from a 16/32/128-bit string
/// or one of bluetoothd's names.
pub fn normalize_uuid(s: &str) -> Option<String> {
    let s = s.trim().to_ascii_lowercase();
    if let Some((_, short)) = NAMES.iter().find(|(n, _)| *n == s) {
        return Some(format!("{short:08x}-0000-1000-8000-00805f9b34fb"));
    }
    let hex = s.strip_prefix("0x").unwrap_or(&s);
    if (hex.len() == 4 || hex.len() == 8) && hex.chars().all(|c| c.is_ascii_hexdigit()) {
        let v = u32::from_str_radix(hex, 16).ok()?;
        return Some(format!("{v:08x}-0000-1000-8000-00805f9b34fb"));
    }
    let parts: Vec<&str> = s.split('-').collect();
    let lens: Vec<usize> = parts.iter().map(|p| p.len()).collect();
    (lens == [8, 4, 4, 4, 12] && parts.iter().all(|p| p.chars().all(|c| c.is_ascii_hexdigit()))).then_some(s)
}

fn opt<'a, T: TryFrom<&'a Value<'a>>>(o: &'a HashMap<String, OwnedValue>, key: &str) -> Option<T> {
    o.get(key).and_then(|v| T::try_from(&**v).ok())
}

pub struct ProfileManager {
    pub ctx: Ctx,
}

#[interface(name = "org.bluez.ProfileManager1")]
impl ProfileManager {
    async fn register_profile(
        &self,
        profile: ObjectPath<'_>,
        uuid: String,
        options: HashMap<String, OwnedValue>,
        #[zbus(header)] hdr: Header<'_>,
    ) -> Result<()> {
        let owner: OwnedUniqueName =
            hdr.sender().ok_or_else(|| BluezError::InvalidArguments("no sender".into()))?.to_owned().into();
        let uuid = normalize_uuid(&uuid).ok_or_else(|| BluezError::InvalidArguments(format!("invalid UUID {uuid}")))?;
        let service = match opt::<&str>(&options, "Service") {
            Some(s) => normalize_uuid(s).ok_or_else(|| BluezError::InvalidArguments(format!("invalid Service {s}")))?,
            None => uuid.clone(),
        };
        let role = opt::<&str>(&options, "Role").unwrap_or("");
        let (server, client) = match role {
            "server" => (true, false),
            "client" => (false, true),
            "" => (true, true),
            r => return Err(BluezError::InvalidArguments(format!("invalid Role {r}"))),
        };
        let channel = opt::<u16>(&options, "Channel").filter(|c| *c > 0);
        let psm = opt::<u16>(&options, "PSM").filter(|p| *p > 0);
        if psm.is_some() && channel.is_none() && server {
            return Err(BluezError::NotSupported("L2CAP profiles are not supported; give a Channel".into()));
        }
        if opt::<&str>(&options, "ServiceRecord").is_some() {
            // Floss builds the record itself from UUID, name and channel.
            info!("profile {uuid}: ignoring the given ServiceRecord");
        }
        let name = opt::<&str>(&options, "Name").map(str::to_string).unwrap_or_else(|| "Serial Port".into());
        let secure = opt::<bool>(&options, "RequireAuthentication").unwrap_or(true)
            || opt::<bool>(&options, "RequireAuthorization").unwrap_or(false);
        let p = Profile {
            owner,
            path: profile.into(),
            uuid,
            service,
            name,
            server,
            client,
            channel,
            secure,
            listeners: BTreeMap::new(),
            connected: BTreeSet::new(),
        };
        let hcis: Vec<i32> = {
            let mut st = self.ctx.state.lock().await;
            if st.profiles.profiles.iter().any(|q| q.uuid == p.uuid) {
                return Err(BluezError::AlreadyExists(format!("a profile for {} is registered", p.uuid)));
            }
            info!("profile registered: {} {} {} (server {server}, client {client})", p.owner, p.path, p.uuid);
            st.profiles.profiles.push(p.clone());
            st.adapters.values().filter(|a| a.powered).map(|a| a.hci).collect()
        };
        if server {
            for hci in hcis {
                listen(&self.ctx, hci, &p).await;
            }
        }
        Ok(())
    }

    async fn unregister_profile(&self, profile: ObjectPath<'_>, #[zbus(header)] hdr: Header<'_>) -> Result<()> {
        let owner: OwnedUniqueName =
            hdr.sender().ok_or_else(|| BluezError::InvalidArguments("no sender".into()))?.to_owned().into();
        let gone = {
            let mut st = self.ctx.state.lock().await;
            let i = st
                .profiles
                .profiles
                .iter()
                .position(|p| p.owner == owner && p.path.as_str() == profile.as_str())
                .ok_or_else(|| BluezError::DoesNotExist("no such profile".into()))?;
            st.profiles.profiles.remove(i)
        };
        close_listeners(&self.ctx, &gone).await;
        Ok(())
    }
}

/// Opens the listener of `p` on `hci` and records it.
async fn listen(ctx: &Ctx, hci: i32, p: &Profile) {
    let l = Listen { name: p.name.clone(), uuid: p.service.clone(), channel: p.channel, secure: p.secure };
    match ctx.backend.socket_listen(hci, l).await {
        Ok(id) => {
            let mut st = ctx.state.lock().await;
            match st.profiles.profiles.iter_mut().find(|q| q.owner == p.owner && q.path == p.path) {
                Some(q) => {
                    q.listeners.insert(hci, id);
                }
                // Unregistered meanwhile.
                None => {
                    drop(st);
                    let _ = ctx.backend.socket_close(hci, id).await;
                }
            }
        }
        Err(e) => warn!("hci{hci}: listening for profile {}: {e:?}", p.uuid),
    }
}

async fn close_listeners(ctx: &Ctx, p: &Profile) {
    for (hci, id) in &p.listeners {
        if let Err(e) = ctx.backend.socket_close(*hci, *id).await {
            debug!("hci{hci}: closing listener {id}: {e:?}");
        }
    }
}

/// An adapter came up: open the listeners of all server profiles.
pub async fn adapter_up(ctx: &Ctx, hci: i32) {
    let todo: Vec<Profile> = {
        let mut st = ctx.state.lock().await;
        st.profiles
            .profiles
            .iter_mut()
            .filter(|p| p.server)
            .map(|p| {
                p.listeners.remove(&hci);
                p.clone()
            })
            .collect()
    };
    for p in todo {
        listen(ctx, hci, &p).await;
    }
}

/// An adapter went down: its listeners and connections are gone with it.
pub async fn adapter_down(ctx: &Ctx, hci: i32) {
    let mut st = ctx.state.lock().await;
    for p in st.profiles.profiles.iter_mut() {
        p.listeners.remove(&hci);
        p.connected.retain(|(h, _)| *h != hci);
    }
}

/// Hands a connection to the profile, in the background: NewConnection may
/// take as long as the program likes.
fn hand_over(ctx: &Ctx, p: &Profile, hci: i32, addr: Address, fd: std::os::fd::OwnedFd) -> tokio::task::JoinHandle<Result<()>> {
    let ctx = ctx.clone();
    let (owner, path, uuid) = (p.owner.clone(), p.path.clone(), p.uuid.clone());
    tokio::spawn(async move {
        let dev = ObjectPath::try_from(device_path(hci, &addr)).unwrap();
        let fd = zbus::zvariant::Fd::from(fd);
        let props: HashMap<&str, Value> = HashMap::new();
        let r = ctx
            .conn
            .call_method(Some(UniqueName::from(&owner)), &path, Some(IFACE), "NewConnection", &(&dev, fd, props))
            .await;
        match r {
            Ok(_) => {
                info!("profile {uuid}: connection from {addr} handed to {owner}{path}");
                let mut st = ctx.state.lock().await;
                if let Some(p) = st.profiles.profiles.iter_mut().find(|q| q.owner == owner && q.path == path) {
                    p.connected.insert((hci, addr));
                }
                Ok(())
            }
            Err(e) => {
                info!("profile {uuid}: NewConnection refused: {e}");
                Err(BluezError::Failed(format!("NewConnection: {e}")))
            }
        }
    })
}

/// A connection on one of our listeners.
pub async fn incoming(ctx: &Ctx, hci: i32, listener: u64, addr: Address, fd: SocketFd) {
    let p = {
        let st = ctx.state.lock().await;
        st.profiles.profiles.iter().find(|p| p.listeners.get(&hci) == Some(&listener)).cloned()
    };
    let (Some(p), Some(fd)) = (p, fd.take()) else {
        debug!("hci{hci}: connection on unknown listener {listener}, dropped");
        return;
    };
    hand_over(ctx, &p, hci, addr, fd);
}

/// Device1.ConnectProfile for a registered client profile; None if no
/// profile has that UUID.
pub async fn connect(ctx: &Ctx, hci: i32, addr: Address, uuid: &str) -> Option<Result<()>> {
    let uuid = normalize_uuid(uuid)?;
    let p = {
        let st = ctx.state.lock().await;
        st.profiles.profiles.iter().find(|p| p.client && p.uuid == uuid).cloned()?
    };
    Some(async {
        let fd = ctx.backend.socket_connect(hci, addr, p.service.clone()).await?;
        hand_over(ctx, &p, hci, addr, fd).await.map_err(|e| BluezError::Failed(format!("{e}")))?
    }
    .await)
}

/// Device1.DisconnectProfile for a registered profile; None if no profile
/// has that UUID.
pub async fn disconnect(ctx: &Ctx, hci: i32, addr: Address, uuid: &str) -> Option<Result<()>> {
    let uuid = normalize_uuid(uuid)?;
    let p = {
        let mut st = ctx.state.lock().await;
        let p = st.profiles.profiles.iter_mut().find(|p| p.uuid == uuid)?;
        if !p.connected.remove(&(hci, addr)) {
            return Some(Err(BluezError::NotConnected("profile not connected".into())));
        }
        p.clone()
    };
    let dev = ObjectPath::try_from(device_path(hci, &addr)).unwrap();
    let r = ctx
        .conn
        .call_method(Some(UniqueName::from(&p.owner)), &p.path, Some(IFACE), "RequestDisconnection", &(&dev,))
        .await;
    Some(r.map(|_| ()).map_err(|e| BluezError::Failed(format!("RequestDisconnection: {e}"))))
}

/// A D-Bus client left: drop its profiles and their listeners.
pub async fn client_gone(ctx: &Ctx, name: &OwnedUniqueName) {
    let gone: Vec<Profile> = {
        let mut st = ctx.state.lock().await;
        let (gone, keep) = std::mem::take(&mut st.profiles.profiles).into_iter().partition(|p| p.owner == *name);
        st.profiles.profiles = keep;
        gone
    };
    for p in gone {
        info!("profile {} gone with its client {name}", p.uuid);
        close_listeners(ctx, &p).await;
    }
}

/// The shim stops: Release to every profile, as bluetoothd does.
pub async fn release_all(ctx: &Ctx) {
    let all = std::mem::take(&mut ctx.state.lock().await.profiles.profiles);
    for p in all {
        close_listeners(ctx, &p).await;
        crate::tree::send_no_reply(ctx, &p.owner, &p.path, IFACE, "Release").await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuids() {
        let spp = "00001101-0000-1000-8000-00805f9b34fb";
        assert_eq!(normalize_uuid("spp").as_deref(), Some(spp));
        assert_eq!(normalize_uuid("0x1101").as_deref(), Some(spp));
        assert_eq!(normalize_uuid("1101").as_deref(), Some(spp));
        assert_eq!(normalize_uuid("00001101-0000-1000-8000-00805F9B34FB").as_deref(), Some(spp));
        assert_eq!(normalize_uuid("nonsense"), None);
    }
}
