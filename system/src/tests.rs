//! End-to-end tests of the BlueZ side against a mock backend on a private
//! dbus-daemon (no Floss and no Bluetooth hardware needed).

use crate::address::Address;
use crate::backend::*;
use crate::tree::{self, Shared, State};
use std::collections::HashMap;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::Mutex;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::{interface, Connection};

#[derive(Default)]
struct Mock {
    calls: StdMutex<Vec<String>>,
}

impl Mock {
    fn log(&self, s: String) {
        self.calls.lock().unwrap().push(s);
    }
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl Backend for Mock {
    fn set_powered(&self, hci: i32, on: bool) -> BoxFut<'_, ()> {
        self.log(format!("powered {hci} {on}"));
        Box::pin(async { Ok(()) })
    }
    fn set_alias(&self, hci: i32, name: &str) -> BoxFut<'_, ()> {
        self.log(format!("alias {hci} {name}"));
        Box::pin(async { Ok(()) })
    }
    fn set_discoverable(&self, hci: i32, on: bool, t: u32) -> BoxFut<'_, ()> {
        self.log(format!("discoverable {hci} {on} {t}"));
        Box::pin(async { Ok(()) })
    }
    fn start_discovery(&self, hci: i32) -> BoxFut<'_, ()> {
        self.log(format!("start_discovery {hci}"));
        Box::pin(async { Ok(()) })
    }
    fn set_accept_incoming(&self, hci: i32, on: bool) -> BoxFut<'_, ()> {
        self.log(format!("accept_incoming {hci} {on}"));
        Box::pin(async { Ok(()) })
    }
    fn stop_discovery(&self, hci: i32) -> BoxFut<'_, ()> {
        self.log(format!("stop_discovery {hci}"));
        Box::pin(async { Ok(()) })
    }
    fn pair(&self, hci: i32, a: Address) -> BoxFut<'_, ()> {
        self.log(format!("pair {hci} {a}"));
        Box::pin(async { Ok(()) })
    }
    fn cancel_pairing(&self, hci: i32, a: Address) -> BoxFut<'_, ()> {
        self.log(format!("cancel_pairing {hci} {a}"));
        Box::pin(async { Ok(()) })
    }
    fn remove_device(&self, hci: i32, a: Address) -> BoxFut<'_, ()> {
        self.log(format!("remove {hci} {a}"));
        Box::pin(async { Ok(()) })
    }
    fn connect(&self, hci: i32, a: Address) -> BoxFut<'_, ()> {
        self.log(format!("connect {hci} {a}"));
        Box::pin(async { Ok(()) })
    }
    fn disconnect(&self, hci: i32, a: Address) -> BoxFut<'_, ()> {
        self.log(format!("disconnect {hci} {a}"));
        Box::pin(async { Ok(()) })
    }
    fn set_device_alias(&self, hci: i32, a: Address, alias: &str) -> BoxFut<'_, ()> {
        self.log(format!("device_alias {hci} {a} {alias}"));
        Box::pin(async { Ok(()) })
    }
    fn reply_pairing(&self, hci: i32, a: Address, req: &PairingRequest, reply: PairingReply) -> BoxFut<'_, ()> {
        let r = match reply {
            PairingReply::Confirm(b) => format!("confirm {b}"),
            PairingReply::Passkey(p) => format!("passkey {p}"),
            PairingReply::Pin(p) => format!("pin {p}"),
            PairingReply::Reject => "reject".into(),
        };
        self.log(format!("reply {hci} {a} {req:?} {r}"));
        Box::pin(async { Ok(()) })
    }
    fn pan_connect(&self, a: Address) -> BoxFut<'_, ()> {
        self.log(format!("pan_connect {a}"));
        Box::pin(async { Ok(()) })
    }
    fn pan_disconnect(&self, a: Address) -> BoxFut<'_, ()> {
        self.log(format!("pan_disconnect {a}"));
        Box::pin(async { Ok(()) })
    }
}

struct Bus {
    daemon: Child,
    address: String,
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
    }
}

/// Starts a dbus-daemon with its own minimal config (the distribution's
/// session.conf is not always usable, e.g. inside a Nix build).
fn private_bus() -> Bus {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("floss-shim-test-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus");
    let _ = std::fs::remove_file(&socket);
    let conf = dir.join("bus.conf");
    std::fs::write(
        &conf,
        format!(
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
            socket.display()
        ),
    )
    .unwrap();
    let mut daemon = Command::new("dbus-daemon")
        .arg(format!("--config-file={}", conf.display()))
        .args(["--nofork", "--print-address"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("dbus-daemon must be in PATH for tests");
    use std::io::BufRead;
    let mut line = String::new();
    std::io::BufReader::new(daemon.stdout.take().unwrap()).read_line(&mut line).unwrap();
    assert!(!line.trim().is_empty(), "dbus-daemon did not print an address");
    Bus { daemon, address: format!("unix:path={}", socket.display()) }
}

async fn connect(bus: &Bus) -> Connection {
    zbus::connection::Builder::address(bus.address.as_str()).unwrap().build().await.unwrap()
}

async fn setup(bus: &Bus) -> (Arc<Shared>, Arc<Mock>, Connection) {
    let server = connect(bus).await;
    let mock = Arc::new(Mock::default());
    let ctx = Arc::new(Shared { conn: server.clone(), backend: mock.clone(), state: Mutex::new(State::default()) });
    tree::export_root(&ctx).await.unwrap();
    server.request_name("org.bluez").await.unwrap();
    (ctx, mock, connect(bus).await)
}

fn addr() -> Address {
    "00:11:22:33:44:55".parse().unwrap()
}

async fn add_adapter_and_device(ctx: &Arc<Shared>) {
    tree::handle_event(ctx, Event::AdapterAdded(AdapterInfo { hci: 0, ..Default::default() })).await.unwrap();
    let info = AdapterInfo {
        hci: 0,
        address: Some("AA:AA:AA:AA:AA:AA".parse().unwrap()),
        name: "floss".into(),
        powered: true,
        ..Default::default()
    };
    tree::handle_event(ctx, Event::AdapterChanged(info)).await.unwrap();
    let mut d = DeviceInfo::new(addr());
    d.name = Some("Kopfhörer".into());
    d.class = Some(0x240404);
    d.rssi = Some(-60);
    tree::handle_event(ctx, Event::DeviceFound { hci: 0, device: d }).await.unwrap();
}

type Managed = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

#[tokio::test]
async fn object_tree_and_properties() {
    let bus = private_bus();
    let (ctx, mock, client) = setup(&bus).await;
    add_adapter_and_device(&ctx).await;

    let om = zbus::fdo::ObjectManagerProxy::builder(&client)
        .destination("org.bluez").unwrap().path("/").unwrap().build().await.unwrap();
    let objs: Managed = om.get_managed_objects().await.unwrap()
        .into_iter().map(|(k, v)| (k, v.into_iter().map(|(i, p)| (i.to_string(), p)).collect())).collect();

    let adapter = &objs[&OwnedObjectPath::try_from("/org/bluez/hci0").unwrap()]["org.bluez.Adapter1"];
    assert_eq!(String::try_from(adapter["Address"].try_clone().unwrap()).unwrap(), "AA:AA:AA:AA:AA:AA");
    assert_eq!(bool::try_from(&adapter["Powered"]).unwrap(), true);

    let dev = &objs[&OwnedObjectPath::try_from("/org/bluez/hci0/dev_00_11_22_33_44_55").unwrap()]["org.bluez.Device1"];
    assert_eq!(String::try_from(dev["Alias"].try_clone().unwrap()).unwrap(), "Kopfhörer");
    assert_eq!(String::try_from(dev["Icon"].try_clone().unwrap()).unwrap(), "audio-headset");
    assert!(dev.contains_key("UUIDs") && dev.contains_key("RSSI"));

    // Property writes go to the backend.
    let props = zbus::fdo::PropertiesProxy::builder(&client)
        .destination("org.bluez").unwrap().path("/org/bluez/hci0").unwrap().build().await.unwrap();
    props.set("org.bluez.Adapter1".try_into().unwrap(), "Powered", Value::from(false)).await.unwrap();
    assert!(mock.calls().contains(&"powered 0 false".to_string()));

    client.call_method(Some("org.bluez"), "/org/bluez/hci0", Some("org.bluez.Adapter1"), "StartDiscovery", &())
        .await.unwrap();
    assert!(mock.calls().contains(&"start_discovery 0".to_string()));
}

#[test]
fn trusted_blocked_persist() {
    let dir = std::env::temp_dir().join(format!("floss-shim-persist-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("devices");
    let _ = std::fs::remove_file(&path);
    let none = dir.join("no-bluez");
    let mut st = State::load_with_bluez(path.clone(), &none);
    st.trusted.insert(addr());
    st.save_for_test();
    let st2 = State::load_with_bluez(path, &none);
    assert!(st2.trusted.contains(&addr()));
    assert!(st2.blocked.is_empty());
}

#[tokio::test]
async fn properties_changed_is_emitted() {
    use futures_util::StreamExt;
    let bus = private_bus();
    let (ctx, _mock, client) = setup(&bus).await;
    add_adapter_and_device(&ctx).await;

    let props = zbus::fdo::PropertiesProxy::builder(&client)
        .destination("org.bluez").unwrap().path("/org/bluez/hci0/dev_00_11_22_33_44_55").unwrap()
        .build().await.unwrap();
    let mut changes = props.receive_properties_changed().await.unwrap();

    let mut d = DeviceInfo::new(addr());
    d.name = Some("Kopfhörer".into());
    d.class = Some(0x240404);
    d.connected = true;
    tree::handle_event(&ctx, Event::DeviceChanged { hci: 0, device: d }).await.unwrap();

    let sig = tokio::time::timeout(Duration::from_secs(5), changes.next()).await.unwrap().unwrap();
    let args = sig.args().unwrap();
    assert_eq!(args.interface_name.as_str(), "org.bluez.Device1");
    assert!(args.changed_properties.contains_key("Connected"));
}

struct TestAgent;

#[interface(name = "org.bluez.Agent1")]
impl TestAgent {
    fn request_confirmation(&self, _device: ObjectPath<'_>, passkey: u32) -> zbus::fdo::Result<()> {
        if passkey == 123456 { Ok(()) } else { Err(zbus::fdo::Error::AccessDenied("wrong".into())) }
    }
    fn request_passkey(&self, _device: ObjectPath<'_>) -> u32 {
        4711
    }
    fn request_authorization(&self, _device: ObjectPath<'_>) {
        *AUTHORIZED.lock().unwrap() += 1;
    }
}

static AUTHORIZED: StdMutex<u32> = StdMutex::new(0);

#[tokio::test]
async fn pairing_goes_through_agent() {
    let bus = private_bus();
    let (ctx, mock, client) = setup(&bus).await;
    add_adapter_and_device(&ctx).await;

    client.object_server().at("/test/agent", TestAgent).await.unwrap();
    client.call_method(Some("org.bluez"), "/org/bluez", Some("org.bluez.AgentManager1"), "RegisterAgent",
        &(ObjectPath::try_from("/test/agent").unwrap(), "KeyboardDisplay")).await.unwrap();

    // Device1.Pair() blocks until the bond finishes.
    let c2 = client.clone();
    let pair = tokio::spawn(async move {
        c2.call_method(Some("org.bluez"), "/org/bluez/hci0/dev_00_11_22_33_44_55", Some("org.bluez.Device1"),
            "Pair", &()).await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(mock.calls().iter().any(|c| c.starts_with("pair 0")));

    tree::handle_event(&ctx, Event::PairingRequest { hci: 0, address: addr(),
        request: PairingRequest::Confirm { passkey: 123456 } }).await.unwrap();
    tree::handle_event(&ctx, Event::PairingRequest { hci: 0, address: addr(),
        request: PairingRequest::EnterPasskey }).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let calls = mock.calls();
    assert!(calls.iter().any(|c| c.contains("Confirm { passkey: 123456 } confirm true")), "{calls:?}");
    assert!(calls.iter().any(|c| c.contains("EnterPasskey passkey 4711")), "{calls:?}");

    tree::handle_event(&ctx, Event::BondFinished { hci: 0, address: addr(), status: 0 }).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), pair).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn failed_bond_maps_to_bluez_error() {
    let bus = private_bus();
    let (ctx, _mock, client) = setup(&bus).await;
    add_adapter_and_device(&ctx).await;
    let c2 = client.clone();
    let pair = tokio::spawn(async move {
        c2.call_method(Some("org.bluez"), "/org/bluez/hci0/dev_00_11_22_33_44_55", Some("org.bluez.Device1"),
            "Pair", &()).await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    tree::handle_event(&ctx, Event::BondFinished { hci: 0, address: addr(), status: 9 }).await.unwrap();
    let err = tokio::time::timeout(Duration::from_secs(5), pair).await.unwrap().unwrap().unwrap_err();
    match err {
        zbus::Error::MethodError(name, _, _) => assert_eq!(name.as_str(), "org.bluez.Error.AuthenticationFailed"),
        e => panic!("unexpected {e}"),
    }
}

/// Floss can report an adapter as enabled (Changed) before it reports it as
/// present (Added); seen in the VM test. Neither order may lose state.
#[tokio::test]
async fn adapter_changed_before_added() {
    let bus = private_bus();
    let (ctx, _mock, client) = setup(&bus).await;
    let info = AdapterInfo { hci: 0, name: "floss".into(), powered: true, ..Default::default() };
    tree::handle_event(&ctx, Event::AdapterChanged(info)).await.unwrap();
    tree::handle_event(&ctx, Event::AdapterAdded(AdapterInfo { hci: 0, ..Default::default() })).await.unwrap();

    let props = zbus::fdo::PropertiesProxy::builder(&client)
        .destination("org.bluez").unwrap().path("/org/bluez/hci0").unwrap().build().await.unwrap();
    let powered = props.get("org.bluez.Adapter1".try_into().unwrap(), "Powered").await.unwrap();
    assert_eq!(bool::try_from(&*powered).unwrap(), true);
}

/// bluetoothctl drops a Device1 that comes before its adapter in
/// GetManagedObjects (seen in the VM test), so parents must come first.
#[tokio::test]
async fn managed_objects_list_parents_first() {
    let bus = private_bus();
    let (ctx, _mock, client) = setup(&bus).await;
    for hci in [1, 0] {
        tree::handle_event(&ctx, Event::AdapterAdded(AdapterInfo { hci, ..Default::default() })).await.unwrap();
        for last in 0..8u8 {
            let d = DeviceInfo::new(Address([0x10, 0x20, 0x30, 0x40, 0x50, last]));
            tree::handle_event(&ctx, Event::DeviceFound { hci, device: d }).await.unwrap();
        }
    }

    let reply = client
        .call_method(Some("org.bluez"), "/", Some("org.freedesktop.DBus.ObjectManager"), "GetManagedObjects", &())
        .await
        .unwrap();
    let body = reply.body();
    let raw: &[u8] = body.data();
    let pos = |needle: &str| {
        raw.windows(needle.len()).position(|w| w == needle.as_bytes()).unwrap_or_else(|| panic!("{needle} missing"))
    };
    let root = pos("/org/bluez\0");
    for hci in [0, 1] {
        let adapter = pos(&format!("/org/bluez/hci{hci}\0"));
        let first_dev = pos(&format!("/org/bluez/hci{hci}/dev_"));
        assert!(root < adapter && adapter < first_dev, "hci{hci}: {root} {adapter} {first_dev}");
    }

    // Still a plain a{oa{sa{sv}}} for ordinary clients.
    let om = zbus::fdo::ObjectManagerProxy::builder(&client)
        .destination("org.bluez").unwrap().path("/").unwrap().build().await.unwrap();
    assert_eq!(om.get_managed_objects().await.unwrap().len(), 1 + 2 + 16);
}

/// Like bluetoothd on Linux >= 6.10: Just Works from our own Pair() still
/// goes to the agent (RequestAuthorization); without an agent it fails.
#[tokio::test]
async fn just_works_asks_agent_like_bluetoothd() {
    let bus = private_bus();
    let (ctx, mock, client) = setup(&bus).await;
    add_adapter_and_device(&ctx).await;

    // No agent: rejected.
    tree::handle_event(&ctx, Event::PairingRequest { hci: 0, address: addr(), request: PairingRequest::Consent })
        .await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(mock.calls().iter().any(|c| c.contains("Consent reject")), "{:?}", mock.calls());

    client.object_server().at("/test/agent", TestAgent).await.unwrap();
    client.call_method(Some("org.bluez"), "/org/bluez", Some("org.bluez.AgentManager1"), "RegisterAgent",
        &(ObjectPath::try_from("/test/agent").unwrap(), "NoInputNoOutput")).await.unwrap();
    let c2 = client.clone();
    let pair = tokio::spawn(async move {
        c2.call_method(Some("org.bluez"), "/org/bluez/hci0/dev_00_11_22_33_44_55", Some("org.bluez.Device1"),
            "Pair", &()).await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    tree::handle_event(&ctx, Event::PairingRequest { hci: 0, address: addr(), request: PairingRequest::Consent })
        .await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(*AUTHORIZED.lock().unwrap(), 1);
    assert!(mock.calls().iter().any(|c| c.contains("Consent confirm true")), "{:?}", mock.calls());

    tree::handle_event(&ctx, Event::BondFinished { hci: 0, address: addr(), status: 0 }).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), pair).await.unwrap().unwrap().unwrap();
}

/// Floss names the adapter "Floss" on every enable; the alias set through
/// BlueZ (or the host name) has to come back, and a powered-off adapter
/// keeps showing its address and name.
#[tokio::test]
async fn alias_survives_power_cycle() {
    let bus = private_bus();
    let (ctx, mock, client) = setup(&bus).await;
    ctx.state.lock().await.default_alias = "myhost".into();
    add_adapter_and_device(&ctx).await;
    assert!(mock.calls().contains(&"alias 0 myhost".to_string()), "{:?}", mock.calls());

    client.call_method(Some("org.bluez"), "/org/bluez/hci0", Some("org.freedesktop.DBus.Properties"), "Set",
        &("org.bluez.Adapter1", "Alias", Value::from("desk"))).await.unwrap();
    tree::handle_event(&ctx, Event::AdapterChanged(AdapterInfo { hci: 0, powered: false, ..Default::default() }))
        .await.unwrap();
    {
        let st = ctx.state.lock().await;
        let a = &st.adapters[&0];
        assert_eq!(a.address, Some("AA:AA:AA:AA:AA:AA".parse().unwrap()));
        // The alias set at power on was shown at once, and stays.
        assert_eq!(a.name, "myhost");
    }
    let n = mock.calls().len();
    let on = AdapterInfo {
        hci: 0, address: Some("AA:AA:AA:AA:AA:AA".parse().unwrap()), name: "Floss".into(), powered: true,
        ..Default::default()
    };
    tree::handle_event(&ctx, Event::AdapterChanged(on)).await.unwrap();
    let after: Vec<_> = mock.calls()[n..].iter().filter(|c| c.starts_with("alias")).cloned().collect();
    assert_eq!(after, ["alias 0 desk".to_string()]);
    assert_eq!(ctx.state.lock().await.adapters[&0].name, "desk");
}

/// Class, Appearance and Icon are absent while unknown, as in bluetoothd.
#[tokio::test]
async fn unknown_class_is_left_out() {
    let bus = private_bus();
    let (ctx, _mock, client) = setup(&bus).await;
    add_adapter_and_device(&ctx).await;
    let other: Address = "00:11:22:33:44:66".parse().unwrap();
    tree::handle_event(&ctx, Event::DeviceFound { hci: 0, device: DeviceInfo::new(other) }).await.unwrap();
    let props = zbus::fdo::PropertiesProxy::builder(&client)
        .destination("org.bluez").unwrap().path("/org/bluez/hci0/dev_00_11_22_33_44_66").unwrap()
        .build().await.unwrap();
    let all = props.get_all("org.bluez.Device1".try_into().unwrap()).await.unwrap();
    for p in ["Class", "Appearance", "Icon", "RSSI"] {
        assert!(!all.contains_key(p), "{p} present: {all:?}");
    }
    assert!(all.contains_key("Address"));
    // A class arriving later is announced without errors.
    let mut d = DeviceInfo::new(other);
    d.class = Some(0x240404);
    tree::handle_event(&ctx, Event::DeviceChanged { hci: 0, device: d }).await.unwrap();
    let all = props.get_all("org.bluez.Device1".try_into().unwrap()).await.unwrap();
    assert!(all.contains_key("Icon"));
}

/// After RemoveDevice, Floss still reports the (now cleared) bond state; that
/// must not bring the object back. A connected unknown device does appear.
#[tokio::test]
async fn removed_device_stays_removed() {
    let bus = private_bus();
    let (ctx, mock, client) = setup(&bus).await;
    add_adapter_and_device(&ctx).await;
    let path = "/org/bluez/hci0/dev_00_11_22_33_44_55";
    client.call_method(Some("org.bluez"), "/org/bluez/hci0", Some("org.bluez.Adapter1"), "RemoveDevice",
        &(ObjectPath::try_from(path).unwrap(),)).await.unwrap();
    assert!(mock.calls().iter().any(|c| c.starts_with("remove")), "{:?}", mock.calls());

    tree::handle_event(&ctx, Event::DeviceChanged { hci: 0, device: DeviceInfo::new(addr()) }).await.unwrap();
    let om = zbus::fdo::ObjectManagerProxy::builder(&client)
        .destination("org.bluez").unwrap().path("/").unwrap().build().await.unwrap();
    let objs = om.get_managed_objects().await.unwrap();
    assert!(!objs.contains_key(&OwnedObjectPath::try_from(path).unwrap()));

    let mut d = DeviceInfo::new(addr());
    d.connected = true;
    tree::handle_event(&ctx, Event::DeviceChanged { hci: 0, device: d }).await.unwrap();
    let objs = om.get_managed_objects().await.unwrap();
    assert!(objs.contains_key(&OwnedObjectPath::try_from(path).unwrap()));
}

/// BlueZ' Trusted/Blocked come along on the first start.
#[test]
fn trusted_imported_from_bluez() {
    let dir = std::env::temp_dir().join(format!("floss-shim-import-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let dev = dir.join("bluez/AA:AA:AA:AA:AA:AA/00:11:22:33:44:55");
    std::fs::create_dir_all(&dev).unwrap();
    std::fs::write(dev.join("info"), "[General]\nName=x\nTrusted=true\nBlocked=false\n\n[LinkKey]\nKey=00\n").unwrap();
    let st = State::load_with_bluez(dir.join("devices"), &dir.join("bluez"));
    assert!(st.trusted.contains(&addr()));
    assert!(st.blocked.is_empty());
    assert!(dir.join("devices").exists(), "import is saved");
}

/// Floss sometimes never reports the end of a failed pairing; Pair() must
/// not hang and a new attempt must be possible.
#[tokio::test]
async fn pairing_times_out() {
    let bus = private_bus();
    let (ctx, mock, client) = setup(&bus).await;
    add_adapter_and_device(&ctx).await;
    ctx.state.lock().await.pair_timeout = Some(Duration::from_millis(300));
    let pair = || client.call_method(Some("org.bluez"), "/org/bluez/hci0/dev_00_11_22_33_44_55",
        Some("org.bluez.Device1"), "Pair", &());
    let err = pair().await.unwrap_err();
    assert!(format!("{err:?}").contains("AuthenticationTimeout"), "{err:?}");
    assert!(mock.calls().iter().any(|c| c.starts_with("cancel_pairing")), "{:?}", mock.calls());
    let err = pair().await.unwrap_err();
    assert!(!format!("{err:?}").contains("InProgress"), "{err:?}");
}

/// Connect() returns when the link is up, and fails like bluetoothd when
/// Floss reports a page timeout.
#[tokio::test]
async fn connect_waits_for_the_link() {
    let bus = private_bus();
    let (ctx, mock, client) = setup(&bus).await;
    add_adapter_and_device(&ctx).await;
    let mut d = ctx.state.lock().await.devices[&(0, addr())].clone();
    d.paired = true;
    tree::handle_event(&ctx, Event::DeviceChanged { hci: 0, device: d }).await.unwrap();
    let c2 = client.clone();
    let connect = move || {
        let c = c2.clone();
        tokio::spawn(async move {
            c.call_method(Some("org.bluez"), "/org/bluez/hci0/dev_00_11_22_33_44_55", Some("org.bluez.Device1"),
                "Connect", &()).await
        })
    };
    let call = connect();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!call.is_finished(), "Connect returned before the link was up");
    tree::handle_event(&ctx, Event::ConnectionFailed { hci: 0, address: addr(), status: 15 }).await.unwrap();
    let err = tokio::time::timeout(Duration::from_secs(5), call).await.unwrap().unwrap().unwrap_err();
    assert!(format!("{err:?}").contains("br-connection-page-timeout"), "{err:?}");

    let call = connect();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut d = ctx.state.lock().await.devices[&(0, addr())].clone();
    d.connected = true;
    tree::handle_event(&ctx, Event::DeviceChanged { hci: 0, device: d }).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), call).await.unwrap().unwrap().unwrap();

    // Connected already (e.g. the link pairing left): connect the profiles,
    // as bluetoothd does, and return right away.
    let before = mock.calls().iter().filter(|c| c.starts_with("connect ")).count();
    tokio::time::timeout(Duration::from_secs(5), connect()).await.unwrap().unwrap().unwrap();
    let after = mock.calls().iter().filter(|c| c.starts_with("connect ")).count();
    assert_eq!(after, before + 1, "{:?}", mock.calls());
}

async fn adapter_prop(client: &Connection, name: &str) -> bool {
    let props = zbus::fdo::PropertiesProxy::builder(client)
        .destination("org.bluez").unwrap().path("/org/bluez/hci0").unwrap().build().await.unwrap();
    bool::try_from(props.get("org.bluez.Adapter1".try_into().unwrap(), name).await.unwrap()).unwrap()
}

/// Agents and discovery sessions belong to their D-Bus client: Pairable is
/// on while an agent is there, discovery keeps going while a client wants
/// it (also when Floss ends it) and stops when the client leaves.
#[tokio::test]
async fn agent_and_discovery_follow_their_client() {
    let bus = private_bus();
    let (ctx, mock, client) = setup(&bus).await;
    add_adapter_and_device(&ctx).await;
    assert!(!adapter_prop(&client, "Pairable").await);

    let other = connect(&bus).await;
    other.object_server().at("/test/agent", TestAgent).await.unwrap();
    other.call_method(Some("org.bluez"), "/org/bluez", Some("org.bluez.AgentManager1"), "RegisterAgent",
        &(ObjectPath::try_from("/test/agent").unwrap(), "NoInputNoOutput")).await.unwrap();
    other.call_method(Some("org.bluez"), "/org/bluez/hci0", Some("org.bluez.Adapter1"), "StartDiscovery", &())
        .await.unwrap();
    assert!(adapter_prop(&client, "Pairable").await);
    assert!(adapter_prop(&client, "Discovering").await);
    assert!(mock.calls().contains(&"accept_incoming 0 true".to_string()), "{:?}", mock.calls());

    // Floss reports discovery on, later off by itself: started again.
    let mut info = ctx.state.lock().await.adapters[&0].clone();
    info.discovering = true;
    tree::handle_event(&ctx, Event::AdapterChanged(info.clone())).await.unwrap();
    info.discovering = false;
    tree::handle_event(&ctx, Event::AdapterChanged(info)).await.unwrap();
    assert_eq!(mock.calls().iter().filter(|c| *c == "start_discovery 0").count(), 2, "{:?}", mock.calls());
    assert!(adapter_prop(&client, "Discovering").await);

    drop(other);
    let mut gone = false;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if ctx.state.lock().await.agents.is_empty() && mock.calls().contains(&"stop_discovery 0".to_string()) {
            gone = true;
            break;
        }
    }
    assert!(gone, "client exit not noticed: {:?}", mock.calls());
    assert!(!adapter_prop(&client, "Pairable").await);
    assert!(!adapter_prop(&client, "Discovering").await);
    assert!(mock.calls().contains(&"accept_incoming 0 false".to_string()), "{:?}", mock.calls());
}

/// Connect on an unpaired BR/EDR device (a phone picked from a scan) pairs
/// first; Floss would otherwise try the profiles without a bond and give up.
#[tokio::test]
async fn connect_pairs_an_unpaired_device_first() {
    let bus = private_bus();
    let (ctx, mock, client) = setup(&bus).await;
    add_adapter_and_device(&ctx).await;
    let c2 = client.clone();
    let call = tokio::spawn(async move {
        c2.call_method(Some("org.bluez"), "/org/bluez/hci0/dev_00_11_22_33_44_55", Some("org.bluez.Device1"),
            "Connect", &()).await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(mock.calls().iter().any(|c| c.starts_with("pair 0")), "{:?}", mock.calls());
    assert!(!mock.calls().iter().any(|c| c.starts_with("connect ")), "connected before the bond: {:?}", mock.calls());

    let mut d = ctx.state.lock().await.devices[&(0, addr())].clone();
    d.paired = true;
    d.bonded = true;
    tree::handle_event(&ctx, Event::DeviceChanged { hci: 0, device: d.clone() }).await.unwrap();
    tree::handle_event(&ctx, Event::BondFinished { hci: 0, address: addr(), status: 0 }).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(mock.calls().iter().any(|c| c.starts_with("connect 0")), "{:?}", mock.calls());

    d.connected = true;
    tree::handle_event(&ctx, Event::DeviceChanged { hci: 0, device: d }).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), call).await.unwrap().unwrap().unwrap();
}

/// A phone that offers a network access point gets Network1; Connect("nap")
/// returns Floss' interface once PAN is up, like bluetoothd's bnep0, and
/// fails when Floss reports the connection gone.
#[tokio::test]
async fn network1_connects_to_the_nap() {
    let bus = private_bus();
    let (ctx, mock, client) = setup(&bus).await;
    add_adapter_and_device(&ctx).await;
    let path = "/org/bluez/hci0/dev_00_11_22_33_44_55";
    let props = zbus::fdo::PropertiesProxy::builder(&client)
        .destination("org.bluez").unwrap().path(path).unwrap().build().await.unwrap();
    let network: zbus::names::InterfaceName = "org.bluez.Network1".try_into().unwrap();
    assert!(props.get_all(network.clone()).await.is_err(), "Network1 without NAP");

    let mut d = ctx.state.lock().await.devices[&(0, addr())].clone();
    d.paired = true;
    d.uuids = vec![tree::NAP_UUID.into()];
    tree::handle_event(&ctx, Event::DeviceChanged { hci: 0, device: d }).await.unwrap();
    let all = props.get_all(network.clone()).await.unwrap();
    assert_eq!(bool::try_from(&all["Connected"]).unwrap(), false);
    assert!(!all.contains_key("Interface"), "{all:?}");

    let c2 = client.clone();
    let call = move |method: &'static str, arg: Option<&'static str>| {
        let c = c2.clone();
        tokio::spawn(async move {
            let r = match arg {
                Some(a) => c.call_method(Some("org.bluez"), path, Some("org.bluez.Network1"), method, &(a,)).await,
                None => c.call_method(Some("org.bluez"), path, Some("org.bluez.Network1"), method, &()).await,
            };
            r.map(|m| if method == "Connect" { m.body().deserialize::<String>().unwrap() } else { String::new() })
        })
    };
    let pan = |state| tree::handle_event(&ctx, Event::Pan { address: addr(), state });

    // Only NAP.
    let err = call("Connect", Some("gn")).await.unwrap().unwrap_err();
    assert!(format!("{err:?}").contains("NotSupported"), "{err:?}");

    // Floss refuses.
    let c = call("Connect", Some("nap"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(mock.calls().contains(&format!("pan_connect {}", addr())), "{:?}", mock.calls());
    pan(PanState::Connecting).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!c.is_finished(), "Connect returned while connecting");
    pan(PanState::Disconnected { status: 1 }).await.unwrap();
    let err = tokio::time::timeout(Duration::from_secs(5), c).await.unwrap().unwrap().unwrap_err();
    assert!(format!("{err:?}").contains("Failed"), "{err:?}");

    // Up, by full UUID.
    let c = call("Connect", Some("00001116-0000-1000-8000-00805f9b34fb"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    pan(PanState::Connecting).await.unwrap();
    pan(PanState::Connected("bt-pan".into())).await.unwrap();
    let iface = tokio::time::timeout(Duration::from_secs(5), c).await.unwrap().unwrap().unwrap();
    assert_eq!(iface, "bt-pan");
    let all = props.get_all(network.clone()).await.unwrap();
    assert_eq!(bool::try_from(&all["Connected"]).unwrap(), true);
    assert_eq!(String::try_from(all["Interface"].try_clone().unwrap()).unwrap(), "bt-pan");
    assert_eq!(String::try_from(all["UUID"].try_clone().unwrap()).unwrap(), tree::NAP_UUID);
    let err = call("Connect", Some("nap")).await.unwrap().unwrap_err();
    assert!(format!("{err:?}").contains("AlreadyConnected"), "{err:?}");

    // Disconnect waits for Floss.
    let c = call("Disconnect", None);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(mock.calls().contains(&format!("pan_disconnect {}", addr())), "{:?}", mock.calls());
    pan(PanState::Disconnecting).await.unwrap();
    pan(PanState::Disconnected { status: 0 }).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), c).await.unwrap().unwrap().unwrap();
    let all = props.get_all(network.clone()).await.unwrap();
    assert_eq!(bool::try_from(&all["Connected"]).unwrap(), false);
    let err = call("Disconnect", None).await.unwrap().unwrap_err();
    assert!(format!("{err:?}").contains("NotConnected"), "{err:?}");
}
