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
    /// What gatt_read returns, by handle.
    values: StdMutex<HashMap<u16, Vec<u8>>>,
    /// Next handle server_add_service hands out.
    next_handle: StdMutex<u16>,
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
    fn gatt_connect(&self, hci: i32, a: Address, direct: bool) -> BoxFut<'_, ()> {
        self.log(format!("gatt_connect {hci} {a} {direct}"));
        Box::pin(async { Ok(()) })
    }
    fn gatt_disconnect(&self, hci: i32, a: Address) -> BoxFut<'_, ()> {
        self.log(format!("gatt_disconnect {hci} {a}"));
        Box::pin(async { Ok(()) })
    }
    fn gatt_read(&self, hci: i32, a: Address, handle: u16, desc: bool) -> BoxFut<'_, Vec<u8>> {
        self.log(format!("gatt_read {hci} {a} {handle:#x} {desc}"));
        let v = self.values.lock().unwrap().get(&handle).cloned();
        Box::pin(async move { v.ok_or_else(|| crate::error::BluezError::NotPermitted("ATT error 0x02".into())) })
    }
    fn gatt_write(&self, hci: i32, a: Address, handle: u16, value: Vec<u8>, kind: WriteKind) -> BoxFut<'_, ()> {
        self.log(format!("gatt_write {hci} {a} {handle:#x} {value:?} {kind:?}"));
        Box::pin(async { Ok(()) })
    }
    fn gatt_write_descriptor(&self, hci: i32, a: Address, handle: u16, value: Vec<u8>) -> BoxFut<'_, ()> {
        self.log(format!("gatt_write_descriptor {hci} {a} {handle:#x} {value:?}"));
        Box::pin(async { Ok(()) })
    }
    fn gatt_register_notify(&self, hci: i32, a: Address, handle: u16, enable: bool) -> BoxFut<'_, ()> {
        self.log(format!("gatt_register_notify {hci} {a} {handle:#x} {enable}"));
        Box::pin(async { Ok(()) })
    }
    fn server_add_service(&self, hci: i32, mut service: GattService) -> BoxFut<'_, GattService> {
        self.log(format!("server_add_service {hci} {}", service.uuid));
        let mut n = self.next_handle.lock().unwrap();
        if *n == 0 {
            *n = 0x28;
        }
        service.handle = *n;
        *n += 1;
        for c in &mut service.characteristics {
            c.handle = *n + 1; // after the declaration
            *n += 2;
            for d in &mut c.descriptors {
                d.handle = *n;
                *n += 1;
            }
        }
        Box::pin(async move { Ok(service) })
    }
    fn server_remove_service(&self, hci: i32, handle: u16) -> BoxFut<'_, ()> {
        self.log(format!("server_remove_service {hci} {handle:#x}"));
        Box::pin(async { Ok(()) })
    }
    fn server_respond(&self, hci: i32, a: Address, id: i32, status: AttStatus, offset: u16, value: Vec<u8>)
        -> BoxFut<'_, ()> {
        self.log(format!("server_respond {hci} {a} {id} {status:#x} {offset} {value:?}"));
        Box::pin(async { Ok(()) })
    }
    fn server_notify(&self, hci: i32, a: Address, handle: u16, confirm: bool, value: Vec<u8>) -> BoxFut<'_, ()> {
        self.log(format!("server_notify {hci} {a} {handle:#x} {confirm} {value:?}"));
        Box::pin(async { Ok(()) })
    }
    fn start_advertising(&self, hci: i32, adv: Advertisement) -> BoxFut<'_, i32> {
        self.log(format!("start_advertising {hci} {} {:02x?}", adv.connectable, adv.data));
        Box::pin(async { Ok(7) })
    }
    fn stop_advertising(&self, hci: i32, id: i32) -> BoxFut<'_, ()> {
        self.log(format!("stop_advertising {hci} {id}"));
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
    fn hf_command(&self, line: String) -> BoxFut<'_, ()> {
        self.log(format!("hf {line}"));
        Box::pin(async { Ok(()) })
    }
    fn socket_listen(&self, hci: i32, l: Listen) -> BoxFut<'_, u64> {
        self.log(format!("socket_listen {hci} {} {} {:?} {}", l.name, l.uuid, l.channel, l.secure));
        let id = {
            let mut h = self.next_handle.lock().unwrap();
            *h += 1;
            *h as u64
        };
        Box::pin(async move { Ok(id) })
    }
    fn socket_close(&self, hci: i32, id: u64) -> BoxFut<'_, ()> {
        self.log(format!("socket_close {hci} {id}"));
        Box::pin(async { Ok(()) })
    }
    fn socket_connect(&self, hci: i32, a: Address, uuid: String) -> BoxFut<'_, std::os::fd::OwnedFd> {
        self.log(format!("socket_connect {hci} {a} {uuid}"));
        Box::pin(async move {
            let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
            ours.set_nonblocking(false).unwrap();
            // The far end: answers "pong" to whatever arrives.
            std::thread::spawn(move || {
                use std::io::{Read, Write};
                let mut ours = ours;
                let mut b = [0u8; 64];
                if let Ok(n) = ours.read(&mut b) {
                    if n > 0 {
                        let _ = ours.write_all(b"pong");
                    }
                }
            });
            Ok(theirs.into())
        })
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
    fn release(&self) {
        *RELEASED.lock().unwrap() += 1;
    }
}

static AUTHORIZED: StdMutex<u32> = StdMutex::new(0);
static RELEASED: StdMutex<u32> = StdMutex::new(0);

/// On exit the shim calls Release on every agent, as bluetoothd does;
/// blueman-applet needs it to register again when org.bluez returns.
#[tokio::test]
async fn agents_are_released_on_exit() {
    let bus = private_bus();
    let (ctx, _mock, client) = setup(&bus).await;
    client.object_server().at("/test/agent", TestAgent).await.unwrap();
    client.call_method(Some("org.bluez"), "/org/bluez", Some("org.bluez.AgentManager1"), "RegisterAgent",
        &(ObjectPath::try_from("/test/agent").unwrap(), "KeyboardDisplay")).await.unwrap();
    tree::release_agents(&ctx).await;
    let mut released = false;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if *RELEASED.lock().unwrap() > 0 {
            released = true;
            break;
        }
    }
    assert!(released, "Release not called");
    assert!(ctx.state.lock().await.agents.is_empty());
}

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

// ---------------------------------------------------------------------------
// GATT client, advertising, GATT server

fn le_addr() -> Address {
    "C0:11:22:33:44:55".parse().unwrap()
}

const LE_DEV: &str = "/org/bluez/hci0/dev_C0_11_22_33_44_55";

async fn add_le_device(ctx: &Arc<Shared>) {
    add_adapter_and_device(ctx).await;
    let mut d = DeviceInfo::new(le_addr());
    d.name = Some("sensor".into());
    d.device_type = DeviceType::Le;
    d.address_type = AddressType::Random;
    tree::handle_event(ctx, Event::DeviceFound { hci: 0, device: d }).await.unwrap();
}

/// Heart rate service at 0x10: measurement (value 0x12, notify, CCCD 0x13),
/// control point (value 0x15, write and write without response).
fn heart_rate() -> Vec<GattService> {
    let u = |s: &str| format!("0000{s}-0000-1000-8000-00805f9b34fb");
    vec![GattService {
        uuid: u("180d"),
        handle: 0x10,
        primary: true,
        characteristics: vec![
            GattCharacteristic {
                uuid: u("2a37"),
                handle: 0x12,
                properties: 0x12, // read, notify
                permissions: 0,
                descriptors: vec![GattDescriptor { uuid: crate::gatt::CCCD_UUID.into(), handle: 0x13, permissions: 0 }],
            },
            GattCharacteristic { uuid: u("2a39"), handle: 0x15, properties: 0x0c, permissions: 0, descriptors: vec![] },
        ],
        includes: vec![],
    }]
}

async fn get_prop(client: &Connection, path: &str, iface: &str, name: &str) -> zbus::Result<OwnedValue> {
    let props = zbus::fdo::PropertiesProxy::builder(client)
        .destination("org.bluez").unwrap().path(path.to_string()).unwrap().build().await.unwrap();
    Ok(props.get(iface.try_into().unwrap(), name).await?)
}

async fn managed_paths(client: &Connection) -> Vec<String> {
    let om = zbus::fdo::ObjectManagerProxy::builder(client)
        .destination("org.bluez").unwrap().path("/").unwrap().build().await.unwrap();
    let mut v: Vec<String> = om.get_managed_objects().await.unwrap().keys().map(|k| k.to_string()).collect();
    v.sort();
    v
}

/// Device1.Connect on an LE device opens our GATT link; the services show
/// up in BlueZ' layout, then read, write and notifications work.
#[tokio::test]
async fn gatt_client_read_write_notify() {
    use futures_util::StreamExt;
    let bus = private_bus();
    let (ctx, mock, client) = setup(&bus).await;
    add_le_device(&ctx).await;

    let c2 = client.clone();
    let connect = tokio::spawn(async move {
        c2.call_method(Some("org.bluez"), LE_DEV, Some("org.bluez.Device1"), "Connect", &()).await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(mock.calls().contains(&format!("gatt_connect 0 {} true", le_addr())), "{:?}", mock.calls());
    assert!(!connect.is_finished());
    tree::handle_event(&ctx, Event::GattConnection { hci: 0, address: le_addr(), connected: true, status: 0 })
        .await.unwrap();
    // Connect answers only once Floss reports the ACL too (Connected).
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!connect.is_finished());
    let mut d = ctx.state.lock().await.devices[&(0, le_addr())].clone();
    d.connected = true;
    tree::handle_event(&ctx, Event::DeviceChanged { hci: 0, device: d }).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), connect).await.unwrap().unwrap().unwrap();
    let connected = get_prop(&client, LE_DEV, "org.bluez.Device1", "Connected").await.unwrap();
    assert!(bool::try_from(&*connected).unwrap());
    let resolved = get_prop(&client, LE_DEV, "org.bluez.Device1", "ServicesResolved").await.unwrap();
    assert!(!bool::try_from(&*resolved).unwrap());

    tree::handle_event(&ctx, Event::GattServices { hci: 0, address: le_addr(), services: heart_rate() })
        .await.unwrap();
    let resolved = get_prop(&client, LE_DEV, "org.bluez.Device1", "ServicesResolved").await.unwrap();
    assert!(bool::try_from(&*resolved).unwrap());
    let svc = format!("{LE_DEV}/service0010");
    let chr = format!("{svc}/char0011");
    let ctl = format!("{svc}/char0014");
    let desc = format!("{chr}/desc0013");
    let paths = managed_paths(&client).await;
    for p in [&svc, &chr, &ctl, &desc] {
        assert!(paths.contains(p), "{p} missing: {paths:?}");
    }
    let uuid = get_prop(&client, &chr, "org.bluez.GattCharacteristic1", "UUID").await.unwrap();
    assert_eq!(String::try_from(uuid).unwrap(), "00002a37-0000-1000-8000-00805f9b34fb");
    let flags = get_prop(&client, &chr, "org.bluez.GattCharacteristic1", "Flags").await.unwrap();
    assert_eq!(Vec::<String>::try_from(flags).unwrap(), ["read", "notify"]);
    let service = get_prop(&client, &desc, "org.bluez.GattDescriptor1", "Characteristic").await.unwrap();
    assert_eq!(OwnedObjectPath::try_from(service).unwrap().as_str(), chr);

    // Read
    mock.values.lock().unwrap().insert(0x12, vec![0x06, 72]);
    let opts: HashMap<&str, Value> = HashMap::new();
    let reply = client.call_method(Some("org.bluez"), chr.as_str(), Some("org.bluez.GattCharacteristic1"),
        "ReadValue", &(opts.clone(),)).await.unwrap();
    assert_eq!(reply.body().deserialize::<Vec<u8>>().unwrap(), [0x06, 72]);
    let value = get_prop(&client, &chr, "org.bluez.GattCharacteristic1", "Value").await.unwrap();
    assert_eq!(Vec::<u8>::try_from(value).unwrap(), [0x06, 72]);
    // A failed read is a BlueZ error.
    let err = client.call_method(Some("org.bluez"), ctl.as_str(), Some("org.bluez.GattCharacteristic1"),
        "ReadValue", &(opts.clone(),)).await.unwrap_err();
    assert!(format!("{err:?}").contains("NotPermitted"), "{err:?}");

    // Write: request by default, command on request.
    client.call_method(Some("org.bluez"), ctl.as_str(), Some("org.bluez.GattCharacteristic1"), "WriteValue",
        &(vec![1u8], opts.clone())).await.unwrap();
    let mut cmd: HashMap<&str, Value> = HashMap::new();
    cmd.insert("type", Value::from("command"));
    client.call_method(Some("org.bluez"), ctl.as_str(), Some("org.bluez.GattCharacteristic1"), "WriteValue",
        &(vec![2u8], cmd)).await.unwrap();
    let calls = mock.calls();
    assert!(calls.iter().any(|c| c.ends_with("0x15 [1] Request")), "{calls:?}");
    assert!(calls.iter().any(|c| c.ends_with("0x15 [2] Command")), "{calls:?}");
    let err = client.call_method(Some("org.bluez"), chr.as_str(), Some("org.bluez.GattCharacteristic1"),
        "WriteValue", &(vec![3u8], opts.clone())).await.unwrap_err();
    assert!(format!("{err:?}").contains("NotPermitted"), "{err:?}");

    // Notifications: CCCD written, values arrive as PropertiesChanged.
    let props = zbus::fdo::PropertiesProxy::builder(&client)
        .destination("org.bluez").unwrap().path(chr.clone()).unwrap().build().await.unwrap();
    let mut changes = props.receive_properties_changed().await.unwrap();
    client.call_method(Some("org.bluez"), chr.as_str(), Some("org.bluez.GattCharacteristic1"), "StartNotify", &())
        .await.unwrap();
    let calls = mock.calls();
    assert!(calls.iter().any(|c| c.ends_with("0x12 true") && c.starts_with("gatt_register_notify")), "{calls:?}");
    assert!(calls.iter().any(|c| c.ends_with("0x13 [1, 0]")), "{calls:?}");
    let notifying = get_prop(&client, &chr, "org.bluez.GattCharacteristic1", "Notifying").await.unwrap();
    assert!(bool::try_from(&*notifying).unwrap());
    tree::handle_event(&ctx, Event::GattNotification { hci: 0, address: le_addr(), handle: 0x12, value: vec![0x06, 99] })
        .await.unwrap();
    let mut got = None;
    while got.is_none() {
        let sig = tokio::time::timeout(Duration::from_secs(5), changes.next()).await.unwrap().unwrap();
        let args = sig.args().unwrap();
        if let Some(v) = args.changed_properties.get("Value") {
            got = Some(Vec::<u8>::try_from(v.try_clone().unwrap()).unwrap());
        }
    }
    assert_eq!(got.unwrap(), [0x06, 99]);
    client.call_method(Some("org.bluez"), chr.as_str(), Some("org.bluez.GattCharacteristic1"), "StopNotify", &())
        .await.unwrap();
    assert!(mock.calls().iter().any(|c| c.ends_with("0x13 [0, 0]")), "{:?}", mock.calls());

    // Disconnect closes our link; losing it drops the objects.
    client.call_method(Some("org.bluez"), LE_DEV, Some("org.bluez.Device1"), "Disconnect", &()).await.unwrap();
    assert!(mock.calls().contains(&format!("gatt_disconnect 0 {}", le_addr())), "{:?}", mock.calls());
    tree::handle_event(&ctx, Event::GattConnection { hci: 0, address: le_addr(), connected: false, status: 0 })
        .await.unwrap();
    assert!(!managed_paths(&client).await.contains(&svc));
    let resolved = get_prop(&client, LE_DEV, "org.bluez.Device1", "ServicesResolved").await.unwrap();
    assert!(!bool::try_from(&*resolved).unwrap());
}

/// An LE link that comes up some other way (pairing, a HID device) gets our
/// client attached without holding the link; BR/EDR links do not.
#[tokio::test]
async fn gatt_attaches_to_le_links() {
    let bus = private_bus();
    let (ctx, mock, _client) = setup(&bus).await;
    add_le_device(&ctx).await;
    let mut d = ctx.state.lock().await.devices[&(0, le_addr())].clone();
    d.connected = true;
    tree::handle_event(&ctx, Event::DeviceChanged { hci: 0, device: d }).await.unwrap();
    let mut d = ctx.state.lock().await.devices[&(0, addr())].clone();
    d.connected = true;
    tree::handle_event(&ctx, Event::DeviceChanged { hci: 0, device: d }).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let calls = mock.calls();
    assert!(calls.contains(&format!("gatt_connect 0 {} false", le_addr())), "{calls:?}");
    assert!(!calls.iter().any(|c| c.starts_with(&format!("gatt_connect 0 {}", addr()))), "{calls:?}");
}

struct TestAdvertisement {
    released: Arc<StdMutex<u32>>,
}

#[interface(name = "org.bluez.LEAdvertisement1")]
impl TestAdvertisement {
    fn release(&self) {
        *self.released.lock().unwrap() += 1;
    }
    #[zbus(property, name = "Type")]
    fn kind(&self) -> String {
        "peripheral".into()
    }
    #[zbus(property, name = "ServiceUUIDs")]
    fn service_uuids(&self) -> Vec<String> {
        vec!["180d".into()]
    }
    #[zbus(property)]
    fn local_name(&self) -> String {
        "shim".into()
    }
    #[zbus(property)]
    fn timeout(&self) -> u16 {
        1
    }
}

#[tokio::test]
async fn advertisement_register_and_timeout() {
    let bus = private_bus();
    let (ctx, mock, client) = setup(&bus).await;
    add_adapter_and_device(&ctx).await;
    let released = Arc::new(StdMutex::new(0));
    client.object_server().at("/test/adv", TestAdvertisement { released: released.clone() }).await.unwrap();
    let opts: HashMap<&str, Value> = HashMap::new();
    let body = (ObjectPath::try_from("/test/adv").unwrap(), opts.clone());
    let register = || client.call_method(Some("org.bluez"), "/org/bluez/hci0", Some("org.bluez.LEAdvertisingManager1"),
        "RegisterAdvertisement", &body);
    register().await.unwrap();
    let calls = mock.calls();
    assert!(calls.iter().any(|c| c == "start_advertising 0 true [03, 03, 0d, 18, 05, 09, 73, 68, 69, 6d]"), "{calls:?}");
    let active = get_prop(&client, "/org/bluez/hci0", "org.bluez.LEAdvertisingManager1", "ActiveInstances").await.unwrap();
    assert_eq!(u8::try_from(&*active).unwrap(), 1);
    let err = register().await.unwrap_err();
    assert!(format!("{err:?}").contains("AlreadyExists"), "{err:?}");

    // Timeout: stopped and released.
    let mut done = false;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if *released.lock().unwrap() == 1 {
            done = true;
            break;
        }
    }
    assert!(done, "not released: {:?}", mock.calls());
    assert!(mock.calls().contains(&"stop_advertising 0 7".to_string()));
    let active = get_prop(&client, "/org/bluez/hci0", "org.bluez.LEAdvertisingManager1", "ActiveInstances").await.unwrap();
    assert_eq!(u8::try_from(&*active).unwrap(), 0);

    // Unregister: stopped, no Release.
    register().await.unwrap();
    client.call_method(Some("org.bluez"), "/org/bluez/hci0", Some("org.bluez.LEAdvertisingManager1"),
        "UnregisterAdvertisement", &(ObjectPath::try_from("/test/adv").unwrap(),)).await.unwrap();
    assert_eq!(mock.calls().iter().filter(|c| *c == "stop_advertising 0 7").count(), 2);
    assert_eq!(*released.lock().unwrap(), 1);
}

#[derive(Clone, Default)]
struct AppLog(Arc<StdMutex<Vec<String>>>);

impl AppLog {
    fn push(&self, s: String) {
        self.0.lock().unwrap().push(s);
    }
    fn get(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

struct AppService;

#[interface(name = "org.bluez.GattService1")]
impl AppService {
    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> String {
        "12345678-1234-5678-1234-56789abcdef0".into()
    }
    #[zbus(property)]
    fn primary(&self) -> bool {
        true
    }
}

struct AppChar {
    log: AppLog,
    value: Vec<u8>,
}

#[interface(name = "org.bluez.GattCharacteristic1")]
impl AppChar {
    fn read_value(&self, options: HashMap<String, OwnedValue>) -> Vec<u8> {
        let offset = options.get("offset").and_then(|v| u16::try_from(v).ok()).unwrap_or(0);
        let device = options.get("device").map(|v| format!("{v:?}")).unwrap_or_default();
        self.log.push(format!("read {offset} {}", device.contains("dev_C0_11")));
        self.value.clone()
    }
    fn write_value(&mut self, value: Vec<u8>, options: HashMap<String, OwnedValue>) -> zbus::fdo::Result<()> {
        let kind = options.get("type").and_then(|v| String::try_from(v.try_clone().ok()?).ok()).unwrap_or_default();
        self.log.push(format!("write {value:?} {kind}"));
        if value.is_empty() {
            return Err(zbus::fdo::Error::Failed("empty".into()));
        }
        self.value = value;
        Ok(())
    }
    fn start_notify(&self) {
        self.log.push("start_notify".into());
    }
    fn stop_notify(&self) {
        self.log.push("stop_notify".into());
    }
    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> String {
        "12345678-1234-5678-1234-56789abcdef1".into()
    }
    #[zbus(property)]
    fn service(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from("/app/service0").unwrap()
    }
    #[zbus(property)]
    fn flags(&self) -> Vec<String> {
        vec!["read".into(), "write".into(), "notify".into()]
    }
    #[zbus(property)]
    fn value(&self) -> Vec<u8> {
        self.value.clone()
    }
}

/// A BlueZ GATT application served through the backend: remote reads and
/// writes reach the application, CCCD writes start its notifications, and
/// its Value changes go out to the subscriber.
#[tokio::test]
async fn gatt_server_application() {
    let bus = private_bus();
    let (ctx, mock, client) = setup(&bus).await;
    add_le_device(&ctx).await;
    let log = AppLog::default();
    let os = client.object_server();
    os.at("/app", zbus::fdo::ObjectManager).await.unwrap();
    os.at("/app/service0", AppService).await.unwrap();
    os.at("/app/service0/char0", AppChar { log: log.clone(), value: vec![5, 6] }).await.unwrap();
    let opts: HashMap<&str, Value> = HashMap::new();
    client.call_method(Some("org.bluez"), "/org/bluez/hci0", Some("org.bluez.GattManager1"), "RegisterApplication",
        &(ObjectPath::try_from("/app").unwrap(), opts)).await.unwrap();
    // Mock handles: service 0x28, declaration 0x29, value 0x2a, CCCD 0x2b.
    assert!(mock.calls().iter().any(|c| c == "server_add_service 0 12345678-1234-5678-1234-56789abcdef0"),
        "{:?}", mock.calls());

    let req = |id: i32, request: ServerRequest| Event::GattServerRequest { hci: 0, address: le_addr(), request_id: id, request };
    let wait_for = |what: String| {
        let mock = mock.clone();
        async move {
            for _ in 0..50 {
                if mock.calls().iter().any(|c| c.starts_with(&what)) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("{what} not seen: {:?}", mock.calls());
        }
    };
    tree::handle_event(&ctx, req(1, ServerRequest::Read { handle: 0x2a, offset: 0 })).await.unwrap();
    wait_for(format!("server_respond 0 {} 1 0x0 0 [5, 6]", le_addr())).await;
    assert!(log.get().contains(&"read 0 true".to_string()), "{:?}", log.get());

    tree::handle_event(&ctx, req(2, ServerRequest::Write {
        handle: 0x2a, offset: 0, value: vec![7, 8], need_response: true, prepare: false })).await.unwrap();
    wait_for(format!("server_respond 0 {} 2 0x0 0 []", le_addr())).await;
    assert!(log.get().contains(&"write [7, 8] request".to_string()), "{:?}", log.get());
    // An application error becomes an ATT error.
    tree::handle_event(&ctx, req(3, ServerRequest::Write {
        handle: 0x2a, offset: 0, value: vec![], need_response: true, prepare: false })).await.unwrap();
    wait_for(format!("server_respond 0 {} 3 0xe", le_addr())).await;

    // Subscribing starts the application's notifications.
    tree::handle_event(&ctx, req(4, ServerRequest::Write {
        handle: 0x2b, offset: 0, value: vec![1, 0], need_response: true, prepare: false })).await.unwrap();
    wait_for(format!("server_respond 0 {} 4 0x0", le_addr())).await;
    assert!(log.get().contains(&"start_notify".to_string()), "{:?}", log.get());
    tree::handle_event(&ctx, req(5, ServerRequest::Read { handle: 0x2b, offset: 0 })).await.unwrap();
    wait_for(format!("server_respond 0 {} 5 0x0 0 [1, 0]", le_addr())).await;

    // A Value change goes out as notification.
    let iface = os.interface::<_, AppChar>("/app/service0/char0").await.unwrap();
    iface.get_mut().await.value = vec![9];
    iface.get().await.value_changed(iface.signal_emitter()).await.unwrap();
    wait_for(format!("server_notify 0 {} 0x2a false [9]", le_addr())).await;

    // The subscriber leaves: notifications stop.
    tree::handle_event(&ctx, Event::GattServerConnection { hci: 0, address: le_addr(), connected: false })
        .await.unwrap();
    for _ in 0..50 {
        if log.get().contains(&"stop_notify".to_string()) { break; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(log.get().contains(&"stop_notify".to_string()), "{:?}", log.get());

    client.call_method(Some("org.bluez"), "/org/bluez/hci0", Some("org.bluez.GattManager1"), "UnregisterApplication",
        &(ObjectPath::try_from("/app").unwrap(),)).await.unwrap();
    assert!(mock.calls().contains(&"server_remove_service 0 0x28".to_string()), "{:?}", mock.calls());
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

/// A Profile1 object that keeps what it is given.
struct TestProfile {
    conns: tokio::sync::mpsc::UnboundedSender<(String, std::os::fd::OwnedFd)>,
    disconnects: tokio::sync::mpsc::UnboundedSender<String>,
}

#[interface(name = "org.bluez.Profile1")]
impl TestProfile {
    fn new_connection(&self, device: ObjectPath<'_>, fd: zbus::zvariant::OwnedFd, _props: HashMap<String, OwnedValue>) {
        let _ = self.conns.send((device.to_string(), fd.into()));
    }
    fn request_disconnection(&self, device: ObjectPath<'_>) {
        let _ = self.disconnects.send(device.to_string());
    }
    fn release(&self) {}
}

/// ProfileManager1: a server profile listens on the powered adapter and
/// gets incoming connections; ConnectProfile connects as client and hands
/// the socket over; DisconnectProfile asks the profile; the listener closes
/// when the client leaves.
#[tokio::test]
async fn profiles_listen_connect_and_follow_their_client() {
    use std::io::{Read, Write};
    let bus = private_bus();
    let (ctx, mock, _client) = setup(&bus).await;
    add_adapter_and_device(&ctx).await;
    let mut d = ctx.state.lock().await.devices[&(0, addr())].clone();
    d.paired = true;
    d.bonded = true;
    tree::handle_event(&ctx, Event::DeviceChanged { hci: 0, device: d }).await.unwrap();

    let app = connect(&bus).await;
    let (ctx_tx, mut conns) = tokio::sync::mpsc::unbounded_channel();
    let (dtx, mut disconnects) = tokio::sync::mpsc::unbounded_channel();
    app.object_server().at("/test/spp", TestProfile { conns: ctx_tx, disconnects: dtx }).await.unwrap();
    let opts: HashMap<&str, Value> = HashMap::from([("Name", Value::from("Test serial")), ("Channel", Value::from(5u16))]);
    app.call_method(Some("org.bluez"), "/org/bluez", Some("org.bluez.ProfileManager1"), "RegisterProfile",
        &(ObjectPath::try_from("/test/spp").unwrap(), "spp", opts)).await.unwrap();
    let spp = "00001101-0000-1000-8000-00805f9b34fb";
    let listen = mock.calls().into_iter().find(|c| c.starts_with("socket_listen 0")).expect("no listener");
    assert_eq!(listen, format!("socket_listen 0 Test serial {spp} Some(5) true"));
    let listener: u64 = ctx.state.lock().await.profiles.profiles[0].listeners[&0];

    // Incoming: the profile gets the device and the socket.
    let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
    tree::handle_event(&ctx, Event::SocketIncoming { hci: 0, listener, address: addr(),
        fd: SocketFd::new(theirs.into()) }).await.unwrap();
    let (dev, fd) = tokio::time::timeout(Duration::from_secs(5), conns.recv()).await.unwrap().unwrap();
    assert_eq!(dev, "/org/bluez/hci0/dev_00_11_22_33_44_55");
    let mut got = std::os::unix::net::UnixStream::from(fd);
    (&ours).write_all(b"hi").unwrap();
    let mut b = [0u8; 2];
    got.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"hi");

    // Outgoing through Device1.ConnectProfile.
    app.call_method(Some("org.bluez"), "/org/bluez/hci0/dev_00_11_22_33_44_55", Some("org.bluez.Device1"),
        "ConnectProfile", &(spp,)).await.unwrap();
    assert!(mock.calls().contains(&format!("socket_connect 0 00:11:22:33:44:55 {spp}")), "{:?}", mock.calls());
    let (_, fd) = tokio::time::timeout(Duration::from_secs(5), conns.recv()).await.unwrap().unwrap();
    let mut s = std::os::unix::net::UnixStream::from(fd);
    s.write_all(b"ping").unwrap();
    let mut b = [0u8; 4];
    s.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"pong");

    app.call_method(Some("org.bluez"), "/org/bluez/hci0/dev_00_11_22_33_44_55", Some("org.bluez.Device1"),
        "DisconnectProfile", &(spp,)).await.unwrap();
    let dev = tokio::time::timeout(Duration::from_secs(5), disconnects.recv()).await.unwrap().unwrap();
    assert_eq!(dev, "/org/bluez/hci0/dev_00_11_22_33_44_55");

    // A second profile for the same UUID is refused.
    let opts: HashMap<&str, Value> = HashMap::new();
    assert!(app.call_method(Some("org.bluez"), "/org/bluez", Some("org.bluez.ProfileManager1"), "RegisterProfile",
        &(ObjectPath::try_from("/test/other").unwrap(), spp, opts)).await.is_err());

    drop(app);
    let mut closed = false;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if mock.calls().contains(&format!("socket_close 0 {listener}")) {
            closed = true;
            break;
        }
    }
    assert!(closed, "listener not closed: {:?}", mock.calls());
    assert!(ctx.state.lock().await.profiles.profiles.is_empty());
}

/// AcquireWrite and AcquireNotify hand out SEQPACKET sockets as bluetoothd:
/// each packet written is a Write Without Response, each notification is a
/// packet, and closing the socket ends it.
#[tokio::test]
async fn gatt_acquire_write_and_notify() {
    use std::os::fd::AsRawFd;
    let bus = private_bus();
    let (ctx, mock, client) = setup(&bus).await;
    add_le_device(&ctx).await;
    tree::handle_event(&ctx, Event::GattConnection { hci: 0, address: le_addr(), connected: true, status: 0 })
        .await.unwrap();
    tree::handle_event(&ctx, Event::GattServices { hci: 0, address: le_addr(), services: heart_rate() })
        .await.unwrap();
    let chr = format!("{LE_DEV}/service0010/char0011");
    let ctl = format!("{LE_DEV}/service0010/char0014");
    let opts: HashMap<&str, Value> = HashMap::new();
    let iface = Some("org.bluez.GattCharacteristic1");
    let send = |fd: &std::os::fd::OwnedFd, data: &[u8]| unsafe {
        libc::send(fd.as_raw_fd(), data.as_ptr().cast(), data.len(), 0)
    };
    let recv = |fd: &std::os::fd::OwnedFd| {
        let mut b = [0u8; 64];
        let n = unsafe { libc::recv(fd.as_raw_fd(), b.as_mut_ptr().cast(), b.len(), 0) };
        b[..n.max(0) as usize].to_vec()
    };
    let flag = |path: String, name: &'static str| {
        let client = client.clone();
        async move { bool::try_from(&*get_prop(&client, &path, "org.bluez.GattCharacteristic1", name).await.unwrap()).unwrap() }
    };

    // Write
    let reply = client.call_method(Some("org.bluez"), ctl.as_str(), iface, "AcquireWrite", &(opts.clone(),))
        .await.unwrap();
    let (fd, mtu): (zbus::zvariant::OwnedFd, u16) = reply.body().deserialize().unwrap();
    let fd: std::os::fd::OwnedFd = fd.into();
    drop(reply); // holds a copy of the fd
    assert_eq!(mtu, 23);
    assert!(flag(ctl.clone(), "WriteAcquired").await);
    assert!(client.call_method(Some("org.bluez"), ctl.as_str(), iface, "AcquireWrite", &(opts.clone(),))
        .await.is_err());
    assert_eq!(send(&fd, &[7, 8]), 2);
    let mut written = false;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if mock.calls().iter().any(|c| c.ends_with("0x15 [7, 8] Command")) {
            written = true;
            break;
        }
    }
    assert!(written, "{:?}", mock.calls());
    drop(fd);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!flag(ctl.clone(), "WriteAcquired").await);
    // Not offered on a characteristic without write without response.
    assert!(client.call_method(Some("org.bluez"), chr.as_str(), iface, "AcquireWrite", &(opts.clone(),))
        .await.is_err());

    // Notify
    let reply = client.call_method(Some("org.bluez"), chr.as_str(), iface, "AcquireNotify", &(opts.clone(),))
        .await.unwrap();
    let (fd, _mtu): (zbus::zvariant::OwnedFd, u16) = reply.body().deserialize().unwrap();
    let fd: std::os::fd::OwnedFd = fd.into();
    drop(reply);
    assert!(mock.calls().iter().any(|c| c.ends_with("0x13 [1, 0]")), "{:?}", mock.calls());
    assert!(flag(chr.clone(), "NotifyAcquired").await);
    // StartNotify is refused meanwhile.
    assert!(client.call_method(Some("org.bluez"), chr.as_str(), iface, "StartNotify", &()).await.is_err());
    tree::handle_event(&ctx, Event::GattNotification { hci: 0, address: le_addr(), handle: 0x12, value: vec![0x06, 77] })
        .await.unwrap();
    assert_eq!(recv(&fd), [0x06, 77]);
    drop(fd);
    let mut stopped = false;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if mock.calls().iter().any(|c| c.ends_with("0x13 [0, 0]")) {
            stopped = true;
            break;
        }
    }
    assert!(stopped, "{:?}", mock.calls());
    assert!(!flag(chr.clone(), "NotifyAcquired").await);
}

/// Telephony1 and Call1 follow the hands-free lines: the phone appears,
/// an incoming call is answered and hung up through Call1, Dial returns
/// the new call once the phone lists it, and the objects go with the link.
#[tokio::test]
async fn telephony_follows_the_phone() {
    use crate::hf::{CurrentCall, HfEvent};
    let bus = private_bus();
    let (ctx, mock, client) = setup(&bus).await;
    add_adapter_and_device(&ctx).await;
    let hf = |event| tree::handle_event(&ctx, Event::Hf { address: addr(), event });
    let tpath = "/org/bluez/hci0/dev_00_11_22_33_44_55/telephony0";
    let props_at = |path: &'static str| {
        let c = client.clone();
        async move {
            let p = zbus::fdo::PropertiesProxy::builder(&c)
                .destination("org.bluez").unwrap().path(path).unwrap().build().await.unwrap();
            let iface = if path.contains("/call") { "org.bluez.Call1" } else { "org.bluez.Telephony1" };
            p.get_all(iface.try_into().unwrap()).await
        }
    };
    let s = |v: &OwnedValue| String::try_from(v.try_clone().unwrap()).unwrap();
    let c2 = client.clone();
    let call = move |path: &'static str, iface: &'static str, method: &'static str, arg: Option<String>| {
        let c = c2.clone();
        tokio::spawn(async move {
            match arg {
                Some(a) => c.call_method(Some("org.bluez"), path, Some(iface), method, &(a,)).await,
                None => c.call_method(Some("org.bluez"), path, Some(iface), method, &()).await,
            }
        })
    };
    let cc = |index, incoming, state, number: &str| CurrentCall { index, incoming, state, multiparty: false, number: number.into() };
    let sent = |m: &Mock, l: &str| m.calls().iter().any(|c| c == &format!("hf {l}"));
    let a = addr();

    hf(HfEvent::Connection { state: 2, peer_feat: 0, chld_feat: 0 }).await.unwrap();
    assert_eq!(s(&props_at(tpath).await.unwrap()["State"]), "slc_connecting");
    hf(HfEvent::Connection { state: 3, peer_feat: 0x40 | 0x80, chld_feat: 0x7f }).await.unwrap();
    hf(HfEvent::Battery(4)).await.unwrap();
    hf(HfEvent::Operator("Tele Kom".into())).await.unwrap();
    let all = props_at(tpath).await.unwrap();
    assert_eq!(s(&all["State"]), "connected");
    assert_eq!(u8::try_from(&all["BattChg"]).unwrap(), 4);
    assert_eq!(s(&all["OperatorName"]), "Tele Kom");
    assert_eq!(s(&all["UUID"]), crate::telephony::HFP_AG_UUID);
    let objects = zbus::fdo::ObjectManagerProxy::builder(&client)
        .destination("org.bluez").unwrap().path("/").unwrap().build().await.unwrap()
        .get_managed_objects().await.unwrap();
    assert!(objects.keys().any(|k| k.as_str() == tpath), "{:?}", objects.keys());

    // Incoming: the indicator asks for the list, the list makes the call.
    hf(HfEvent::CallSetup(1)).await.unwrap();
    assert!(sent(&mock, &format!("query_calls {a}")), "{:?}", mock.calls());
    hf(HfEvent::Calls(vec![cc(1, true, 4, "+49151")])).await.unwrap();
    let c1 = "/org/bluez/hci0/dev_00_11_22_33_44_55/telephony0/call1";
    let all = props_at(c1).await.unwrap();
    assert_eq!(s(&all["State"]), "incoming");
    assert_eq!(s(&all["LineIdentification"]), "+49151");
    call(c1, "org.bluez.Call1", "Answer", None).await.unwrap().unwrap();
    assert!(sent(&mock, &format!("answer {a}")));
    hf(HfEvent::Call(1)).await.unwrap();
    hf(HfEvent::CallSetup(0)).await.unwrap();
    hf(HfEvent::Calls(vec![cc(1, true, 0, "+49151")])).await.unwrap();
    assert_eq!(s(&props_at(c1).await.unwrap()["State"]), "active");
    let err = call(c1, "org.bluez.Call1", "Answer", None).await.unwrap().unwrap_err();
    assert!(format!("{err:?}").contains("InvalidState"), "{err:?}");
    call(tpath, "org.bluez.Telephony1", "SendTones", Some("1#".into())).await.unwrap().unwrap();
    assert!(sent(&mock, &format!("dtmf {a} 1")) && sent(&mock, &format!("dtmf {a} #")));
    call(c1, "org.bluez.Call1", "Hangup", None).await.unwrap().unwrap();
    assert!(sent(&mock, &format!("hangup {a}")));
    hf(HfEvent::Call(0)).await.unwrap();
    assert!(props_at(c1).await.is_err(), "call1 still there");

    // Dial returns the call the phone lists next.
    let d = call(tpath, "org.bluez.Telephony1", "Dial", Some("tel:+49 531 1".into()));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(sent(&mock, &format!("dial {a} +495311")), "{:?}", mock.calls());
    assert!(!d.is_finished());
    hf(HfEvent::CallSetup(2)).await.unwrap();
    hf(HfEvent::Calls(vec![cc(2, false, 2, "+495311")])).await.unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(5), d).await.unwrap().unwrap().unwrap();
    let path: OwnedObjectPath = reply.body().deserialize().unwrap();
    assert_eq!(path.as_str(), "/org/bluez/hci0/dev_00_11_22_33_44_55/telephony0/call2");
    assert_eq!(s(&props_at("/org/bluez/hci0/dev_00_11_22_33_44_55/telephony0/call2").await.unwrap()["State"]), "dialing");

    // A refused dial fails.
    let d = call(tpath, "org.bluez.Telephony1", "Dial", Some("tel:110".into()));
    tokio::time::sleep(Duration::from_millis(200)).await;
    hf(HfEvent::Result { kind: 1, cme: 0 }).await.unwrap();
    let err = tokio::time::timeout(Duration::from_secs(5), d).await.unwrap().unwrap().unwrap_err();
    assert!(format!("{err:?}").contains("Failed"), "{err:?}");
    let err = call(tpath, "org.bluez.Telephony1", "Dial", Some("mailto:x".into())).await.unwrap().unwrap_err();
    assert!(format!("{err:?}").contains("InvalidArguments"), "{err:?}");

    // The link goes: calls and Telephony1 with it.
    hf(HfEvent::Connection { state: 0, peer_feat: 0, chld_feat: 0 }).await.unwrap();
    assert!(props_at(tpath).await.is_err());
    assert!(props_at("/org/bluez/hci0/dev_00_11_22_33_44_55/telephony0/call2").await.is_err());
    assert!(ctx.state.lock().await.telephony.is_empty());
}
