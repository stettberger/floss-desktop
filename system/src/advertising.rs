//! `org.bluez.LEAdvertisingManager1` on `/org/bluez/hciN`, on top of
//! Floss' advertising sets.
//!
//! A BlueZ client exports an `org.bluez.LEAdvertisement1` object and
//! registers it; the shim reads its properties once, builds the advertising
//! data itself (Floss' structured AdvertiseData cannot carry a custom local
//! name, appearance or raw `Data`) and starts one Floss advertising set for
//! it. bluetoothd ends an advertisement when its Timeout expires or its
//! client leaves; so does the shim, calling Release in the first case.

use crate::backend::Advertisement;
use crate::error::{BluezError, Result};
use crate::tree::{sender, Ctx};
use log::{debug, info, warn};
use std::collections::HashMap;
use std::time::Duration;
use zbus::message::Header;
use zbus::names::{OwnedUniqueName, UniqueName};
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::interface;

/// Floss rotates legacy sets when the controller has fewer; bluetoothd
/// reports what the controller offers. Five is what typical controllers
/// report through bluetoothd.
const MAX_INSTANCES: u8 = 5;
const MAX_LEGACY_LEN: usize = 31;

pub struct Registered {
    pub hci: i32,
    pub owner: OwnedUniqueName,
    pub path: OwnedObjectPath,
    pub id: i32,
}

#[derive(Default)]
pub struct AdvState {
    pub ads: Vec<Registered>,
}

// ---------------------------------------------------------------------------
// Building the advertising data

/// AD types (Assigned Numbers 2.3).
mod ad {
    pub const UUID16_COMPLETE: u8 = 0x03;
    pub const UUID32_COMPLETE: u8 = 0x05;
    pub const UUID128_COMPLETE: u8 = 0x07;
    pub const NAME_SHORT: u8 = 0x08;
    pub const NAME_COMPLETE: u8 = 0x09;
    pub const TX_POWER: u8 = 0x0a;
    pub const SOLICIT16: u8 = 0x14;
    pub const SOLICIT128: u8 = 0x15;
    pub const SERVICE_DATA16: u8 = 0x16;
    pub const APPEARANCE: u8 = 0x19;
    pub const SOLICIT32: u8 = 0x1f;
    pub const SERVICE_DATA32: u8 = 0x20;
    pub const SERVICE_DATA128: u8 = 0x21;
    pub const MANUFACTURER: u8 = 0xff;
}

const BASE_UUID_TAIL: &str = "-0000-1000-8000-00805f9b34fb";

/// A UUID in its shortest form, little endian, as advertising data wants
/// it. Accepts "180d", "0000180d", and full 128-bit strings.
pub fn uuid_le(s: &str) -> Option<Vec<u8>> {
    let s = s.to_ascii_lowercase();
    let full = match s.len() {
        4 => format!("0000{s}{BASE_UUID_TAIL}"),
        8 => format!("{s}{BASE_UUID_TAIL}"),
        36 => s,
        _ => return None,
    };
    let hex: String = full.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 {
        return None;
    }
    let bytes: Vec<u8> =
        (0..16).map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)).collect::<std::result::Result<_, _>>().ok()?;
    let short = full.ends_with(BASE_UUID_TAIL);
    let mut out = if short && full.starts_with("0000") {
        bytes[2..4].to_vec()
    } else if short {
        bytes[0..4].to_vec()
    } else {
        bytes
    };
    out.reverse();
    Some(out)
}

fn push(out: &mut Vec<u8>, ty: u8, data: &[u8]) {
    out.push(data.len() as u8 + 1);
    out.push(ty);
    out.extend_from_slice(data);
}

/// Lists of UUIDs grouped by size, one AD structure per size.
fn push_uuids(out: &mut Vec<u8>, uuids: &[String], types: [u8; 3]) -> Result<()> {
    let mut by_len: [Vec<u8>; 3] = Default::default();
    for u in uuids {
        let b = uuid_le(u).ok_or_else(|| BluezError::InvalidArguments(format!("bad UUID {u}")))?;
        let i = match b.len() {
            2 => 0,
            4 => 1,
            _ => 2,
        };
        by_len[i].extend(b);
    }
    for (bytes, ty) in by_len.iter().zip(types) {
        if !bytes.is_empty() {
            push(out, ty, bytes);
        }
    }
    Ok(())
}

fn get<'a, T: TryFrom<&'a OwnedValue>>(props: &'a HashMap<String, OwnedValue>, key: &str) -> Option<T> {
    props.get(key).and_then(|v| T::try_from(v).ok())
}

fn get_owned<T>(props: &HashMap<String, OwnedValue>, key: &str) -> Option<T>
where
    T: TryFrom<OwnedValue>,
{
    props.get(key).and_then(|v| v.try_clone().ok()).and_then(|v| T::try_from(v).ok())
}

/// Bytes out of a variant that holds `ay` (possibly wrapped once more).
fn bytes_of(v: &Value<'_>) -> Option<Vec<u8>> {
    match v {
        Value::Value(inner) => bytes_of(inner),
        other => Vec::<u8>::try_from(other.try_clone().ok()?).ok(),
    }
}

/// Builds the Floss request from LEAdvertisement1 properties.
/// `adapter_name` serves for Includes "local-name" without LocalName.
pub fn build(props: &HashMap<String, OwnedValue>, adapter_name: &str) -> Result<Advertisement> {
    let kind: String = get_owned(props, "Type").unwrap_or_else(|| "peripheral".into());
    let connectable = match kind.as_str() {
        "peripheral" => true,
        "broadcast" => false,
        other => return Err(BluezError::InvalidArguments(format!("unknown Type {other}"))),
    };
    let includes: Vec<String> = get_owned(props, "Includes").unwrap_or_default();
    let mut data = vec![];

    let uuids: Vec<String> = get_owned(props, "ServiceUUIDs").unwrap_or_default();
    push_uuids(&mut data, &uuids, [ad::UUID16_COMPLETE, ad::UUID32_COMPLETE, ad::UUID128_COMPLETE])?;
    let solicit: Vec<String> = get_owned(props, "SolicitUUIDs").unwrap_or_default();
    push_uuids(&mut data, &solicit, [ad::SOLICIT16, ad::SOLICIT32, ad::SOLICIT128])?;

    if let Some(md) = get_owned::<HashMap<u16, OwnedValue>>(props, "ManufacturerData") {
        let mut ids: Vec<_> = md.keys().copied().collect();
        ids.sort();
        for id in ids {
            let bytes = bytes_of(&md[&id]).ok_or_else(|| BluezError::InvalidArguments("ManufacturerData".into()))?;
            let mut d = id.to_le_bytes().to_vec();
            d.extend(bytes);
            push(&mut data, ad::MANUFACTURER, &d);
        }
    }
    if let Some(sd) = get_owned::<HashMap<String, OwnedValue>>(props, "ServiceData") {
        let mut keys: Vec<_> = sd.keys().cloned().collect();
        keys.sort();
        for k in keys {
            let mut d = uuid_le(&k).ok_or_else(|| BluezError::InvalidArguments(format!("bad UUID {k}")))?;
            let ty = match d.len() {
                2 => ad::SERVICE_DATA16,
                4 => ad::SERVICE_DATA32,
                _ => ad::SERVICE_DATA128,
            };
            d.extend(bytes_of(&sd[&k]).ok_or_else(|| BluezError::InvalidArguments("ServiceData".into()))?);
            push(&mut data, ty, &d);
        }
    }
    if let Some(raw) = get_owned::<HashMap<u8, OwnedValue>>(props, "Data") {
        let mut types: Vec<_> = raw.keys().copied().collect();
        types.sort();
        for t in types {
            let d = bytes_of(&raw[&t]).ok_or_else(|| BluezError::InvalidArguments("Data".into()))?;
            push(&mut data, t, &d);
        }
    }

    let tx_power: i16 = get(props, "TxPower").unwrap_or(127);
    if includes.iter().any(|i| i == "tx-power") {
        // The stack fills in the real level.
        push(&mut data, ad::TX_POWER, &[if tx_power == 127 { 0 } else { tx_power as i8 as u8 }]);
    }
    let appearance: Option<u16> = get(props, "Appearance");
    if let Some(a) = appearance {
        push(&mut data, ad::APPEARANCE, &a.to_le_bytes());
    }
    let name: Option<String> = get_owned(props, "LocalName")
        .or_else(|| includes.iter().any(|i| i == "local-name").then(|| adapter_name.to_string()))
        .filter(|n: &String| !n.is_empty());
    if let Some(name) = name {
        // Flags take 3 bytes, added by the stack.
        let room = MAX_LEGACY_LEN.saturating_sub(3 + data.len() + 2);
        if name.len() <= room {
            push(&mut data, ad::NAME_COMPLETE, name.as_bytes());
        } else if room > 0 {
            let mut cut = room;
            while !name.is_char_boundary(cut) {
                cut -= 1;
            }
            push(&mut data, ad::NAME_SHORT, &name.as_bytes()[..cut]);
        }
    }

    // bluetoothd: General Discoverable when asked for, or by default for a
    // peripheral.
    let discoverable: bool = get(props, "Discoverable").unwrap_or(connectable);
    let min_ms: Option<u32> = get(props, "MinInterval");
    let interval = min_ms.map(|ms| (ms * 8 / 5).max(32)).unwrap_or(160);
    let secondary_phy = match get_owned::<String>(props, "SecondaryChannel").as_deref() {
        Some("2M") => 2,
        Some("Coded") => 3,
        _ => 1,
    };
    let legacy = data.len() + 3 <= MAX_LEGACY_LEN;
    Ok(Advertisement {
        connectable,
        discoverable,
        data,
        legacy,
        interval,
        tx_power: tx_power.clamp(-127, 127) as i8,
        secondary_phy,
    })
}

// ---------------------------------------------------------------------------
// org.bluez.LEAdvertisingManager1

pub struct AdvertisingManager {
    ctx: Ctx,
    hci: i32,
}

impl AdvertisingManager {
    pub fn new(ctx: Ctx, hci: i32) -> Self {
        AdvertisingManager { ctx, hci }
    }

    async fn active(&self) -> u8 {
        self.ctx.state.lock().await.adv.ads.iter().filter(|a| a.hci == self.hci).count() as u8
    }
}

#[interface(name = "org.bluez.LEAdvertisingManager1")]
impl AdvertisingManager {
    async fn register_advertisement(
        &self,
        advertisement: ObjectPath<'_>,
        _options: HashMap<String, Value<'_>>,
        #[zbus(header)] hdr: Header<'_>,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> Result<()> {
        let owner = sender(&hdr)?;
        let (exists, active, name) = {
            let st = self.ctx.state.lock().await;
            let exists = st.adv.ads.iter().any(|a| a.owner == owner && a.path.as_str() == advertisement.as_str());
            let active = st.adv.ads.iter().filter(|a| a.hci == self.hci).count() as u8;
            (exists, active, st.adapters.get(&self.hci).map(|a| a.name.clone()).unwrap_or_default())
        };
        if exists {
            return Err(BluezError::AlreadyExists("Advertisement already registered".into()));
        }
        if active >= MAX_INSTANCES {
            return Err(BluezError::NotPermitted("Maximum advertisements reached".into()));
        }
        let reply = self
            .ctx
            .conn
            .call_method(
                Some(UniqueName::from(&owner)),
                &advertisement,
                Some("org.freedesktop.DBus.Properties"),
                "GetAll",
                &("org.bluez.LEAdvertisement1",),
            )
            .await
            .map_err(|e| BluezError::Failed(format!("reading the advertisement: {e}")))?;
        let props: HashMap<String, OwnedValue> = reply.body().deserialize()?;
        let adv = build(&props, &name)?;
        debug!("hci{}: advertisement {owner}{advertisement}: {adv:?}", self.hci);
        let id = self.ctx.backend.start_advertising(self.hci, adv).await?;
        info!("hci{}: advertising set {id} for {owner}{advertisement}", self.hci);
        self.ctx.state.lock().await.adv.ads.push(Registered {
            hci: self.hci,
            owner: owner.clone(),
            path: advertisement.clone().into(),
            id,
        });
        let _ = self.active_instances_changed(&em).await;
        let _ = self.supported_instances_changed(&em).await;

        let timeout: Option<u16> = props.get("Timeout").and_then(|v| u16::try_from(v).ok()).filter(|t| *t > 0);
        if let Some(t) = timeout {
            let ctx = self.ctx.clone();
            let hci = self.hci;
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(t.into())).await;
                debug!("hci{hci}: advertising set {id} timed out");
                if ctx.state.lock().await.adv.ads.iter().any(|a| a.hci == hci && a.id == id) {
                    let _ = ctx.backend.stop_advertising(hci, id).await;
                    stopped(&ctx, hci, id).await;
                }
            });
        }
        Ok(())
    }

    async fn unregister_advertisement(
        &self,
        advertisement: ObjectPath<'_>,
        #[zbus(header)] hdr: Header<'_>,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> Result<()> {
        let owner = sender(&hdr)?;
        let found = {
            let mut st = self.ctx.state.lock().await;
            let i = st.adv.ads.iter().position(|a| {
                a.hci == self.hci && a.owner == owner && a.path.as_str() == advertisement.as_str()
            });
            i.map(|i| st.adv.ads.remove(i))
        };
        let Some(ad) = found else {
            return Err(BluezError::DoesNotExist("Advertisement not registered".into()));
        };
        self.ctx.backend.stop_advertising(self.hci, ad.id).await?;
        let _ = self.active_instances_changed(&em).await;
        let _ = self.supported_instances_changed(&em).await;
        Ok(())
    }

    #[zbus(property)]
    async fn active_instances(&self) -> u8 {
        self.active().await
    }

    #[zbus(property)]
    async fn supported_instances(&self) -> u8 {
        MAX_INSTANCES.saturating_sub(self.active().await)
    }

    #[zbus(property)]
    async fn supported_includes(&self) -> Vec<String> {
        vec!["tx-power".into(), "appearance".into(), "local-name".into()]
    }

    #[zbus(property)]
    async fn supported_secondary_channels(&self) -> Vec<String> {
        vec!["1M".into(), "2M".into(), "Coded".into()]
    }

    #[zbus(property)]
    async fn supported_capabilities(&self) -> HashMap<String, OwnedValue> {
        let mut m = HashMap::new();
        m.insert("MaxAdvLen".into(), OwnedValue::from(MAX_LEGACY_LEN as u8));
        m.insert("MaxScnRspLen".into(), OwnedValue::from(MAX_LEGACY_LEN as u8));
        m
    }

    #[zbus(property)]
    async fn supported_features(&self) -> Vec<String> {
        vec![]
    }
}

/// The set ended without its owner asking (timeout, stack): forget it and
/// tell the owner through Release, as bluetoothd does.
pub async fn stopped(ctx: &Ctx, hci: i32, id: i32) {
    let found = {
        let mut st = ctx.state.lock().await;
        let i = st.adv.ads.iter().position(|a| a.hci == hci && a.id == id);
        i.map(|i| st.adv.ads.remove(i))
    };
    let Some(ad) = found else { return };
    info!("hci{hci}: advertisement {}{} released", ad.owner, ad.path);
    if let Err(e) = ctx
        .conn
        .call_method(Some(UniqueName::from(&ad.owner)), &ad.path, Some("org.bluez.LEAdvertisement1"), "Release", &())
        .await
    {
        debug!("Release: {e}");
    }
    emit_counts(ctx, hci).await;
}

async fn emit_counts(ctx: &Ctx, hci: i32) {
    let path = crate::address::adapter_path(hci);
    if let Ok(iface) = ctx.conn.object_server().interface::<_, AdvertisingManager>(path.as_str()).await {
        let m = iface.get().await;
        let _ = m.active_instances_changed(iface.signal_emitter()).await;
        let _ = m.supported_instances_changed(iface.signal_emitter()).await;
    }
}

/// A D-Bus client left: stop its advertisements.
pub async fn client_gone(ctx: &Ctx, name: &OwnedUniqueName) {
    let gone: Vec<Registered> = {
        let mut st = ctx.state.lock().await;
        let (gone, keep) = std::mem::take(&mut st.adv.ads).into_iter().partition(|a| a.owner == *name);
        st.adv.ads = keep;
        gone
    };
    for ad in gone {
        debug!("hci{}: owner of advertising set {} left", ad.hci, ad.id);
        if let Err(e) = ctx.backend.stop_advertising(ad.hci, ad.id).await {
            warn!("stopping advertising set {}: {e:?}", ad.id);
        }
        emit_counts(ctx, ad.hci).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props(list: Vec<(&str, Value<'static>)>) -> HashMap<String, OwnedValue> {
        list.into_iter().map(|(k, v)| (k.to_string(), OwnedValue::try_from(v).unwrap())).collect()
    }

    #[test]
    fn uuids_shortest_little_endian() {
        assert_eq!(uuid_le("180d").unwrap(), [0x0d, 0x18]);
        assert_eq!(uuid_le("0000180D-0000-1000-8000-00805f9b34fb").unwrap(), [0x0d, 0x18]);
        assert_eq!(uuid_le("12345678-0000-1000-8000-00805f9b34fb").unwrap(), [0x78, 0x56, 0x34, 0x12]);
        let long = uuid_le("6e400001-b5a3-f393-e0a9-e50e24dcca9e").unwrap();
        assert_eq!(long.len(), 16);
        assert_eq!(long[0], 0x9e);
        assert_eq!(long[15], 0x6e);
        assert!(uuid_le("xyz").is_none());
    }

    #[test]
    fn builds_advertising_data() {
        let mut md: HashMap<u16, Value<'static>> = HashMap::new();
        md.insert(0xffff, Value::from(vec![1u8, 2]));
        let p = props(vec![
            ("Type", Value::from("peripheral")),
            ("ServiceUUIDs", Value::from(vec!["180d".to_string()])),
            ("ManufacturerData", Value::from(md)),
            ("LocalName", Value::from("shim")),
        ]);
        let a = build(&p, "adapter").unwrap();
        assert!(a.connectable && a.discoverable && a.legacy);
        assert_eq!(
            a.data,
            [3, 0x03, 0x0d, 0x18, 5, 0xff, 0xff, 0xff, 1, 2, 5, 0x09, b's', b'h', b'i', b'm']
        );
    }

    #[test]
    fn long_name_is_shortened() {
        let p = props(vec![
            ("Type", Value::from("broadcast")),
            ("Includes", Value::from(vec!["local-name".to_string()])),
        ]);
        let a = build(&p, &"x".repeat(40)).unwrap();
        assert!(!a.connectable);
        assert_eq!(a.data[1], 0x08);
        assert_eq!(a.data.len() + 3, MAX_LEGACY_LEN);
    }
}
