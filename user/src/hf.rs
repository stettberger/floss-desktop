//! Calls through a phone: the hands-free role.
//!
//! Floss' HF client (our patch, nix/patches/floss-hf-client.patch) serves
//! its state as lines on a Unix socket and takes commands there (protocol in
//! floss_hf_client.cc). Here:
//!
//! - The phone's battery level goes to Floss' BatteryProviderManager, so
//!   floss-desktop-system shows it as org.bluez.Battery1 (GNOME, UPower).
//! - While the phone routes a call to us (SCO), the caller's voice plays as
//!   a PipeWire playback stream and the default microphone goes to the
//!   phone, over the same SCO socket and thread as a headset's call.
//! - An incoming call shows a desktop notification with Answer and Decline
//!   (FLOSS_DESKTOP_USER_CALL_NOTIFICATIONS=off leaves calls to an app of
//!   its own, which uses org.bluez.Telephony1 from floss-desktop-system).
//! - org.floss_desktop_user.Phone1 on the session bus answers, hangs up and
//!   dials, for scripts and desktop integrations.

use crate::floss::connect_retry;
use crate::sco::Sco;
use crate::{Cmd, MicRing, Ring, FRAME, MIC_RATE, RATE};
use ringbuf::traits::Split;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio_stream::StreamExt;
use zbus::zvariant::{ObjectPath, Value};
use zbus::{interface, proxy, Connection};

const SOCKET: &str = "/var/run/bluetooth/audio/.hf_client";
const SCO_SOCKET: &str = "/var/run/bluetooth/audio/.sco_data";
const PROVIDER_CB: &str = "/org/floss_desktop_user/battery_provider";
const PHONE_PATH: &str = "/org/floss_desktop_user/phone";
/// HFP 1.8 Hands-Free UUID, as the source of the battery level.
const HF_UUID: &str = "0000111e-0000-1000-8000-00805f9b34fb";

/// One phone's state as the stack reports it.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Phone {
    pub connection: i32,
    pub audio: i32,
    /// 0..5, -1 unknown.
    pub battery: i32,
    pub call: i32,
    pub callsetup: i32,
    pub caller: String,
}

/// A line from the stack, parsed.
#[derive(Debug, PartialEq)]
enum Event {
    Hello,
    Connection { addr: String, state: i32 },
    Audio { addr: String, state: i32 },
    Battery { addr: String, level: i32 },
    Call { addr: String, on: i32 },
    CallSetup { addr: String, state: i32 },
    Clip { addr: String, number: String },
    Ring { addr: String },
    Other,
}

fn parse(line: &str) -> Option<Event> {
    let mut f = line.splitn(3, ' ');
    let what = f.next()?;
    if what == "hello" {
        return Some(Event::Hello);
    }
    let addr = f.next()?.to_uppercase();
    let rest = f.next().unwrap_or("");
    let num = || rest.split(' ').next().and_then(|v| v.parse::<i32>().ok());
    Some(match what {
        "connection" => Event::Connection { addr, state: num()? },
        "audio" => Event::Audio { addr, state: num()? },
        "battery" => Event::Battery { addr, level: num()? },
        "call" => Event::Call { addr, on: num()? },
        "callsetup" => Event::CallSetup { addr, state: num()? },
        "clip" => Event::Clip { addr, number: rest.to_string() },
        "ring" => Event::Ring { addr },
        _ => Event::Other,
    })
}

/// bthf_client_audio_state_t -> the codec's sample rate.
fn audio_rate(state: i32) -> Option<u32> {
    match state {
        2 => Some(8_000),   // CVSD
        3 => Some(16_000),  // mSBC
        4 => Some(32_000),  // LC3-SWB
        _ => None,
    }
}

type Phones = Arc<Mutex<HashMap<String, Phone>>>;

#[proxy(interface = "org.chromium.bluetooth.BatteryProviderManager", default_service = "org.chromium.bluetooth")]
trait BatteryProviderManager {
    fn register_battery_provider(&self, cb: &ObjectPath<'_>) -> zbus::Result<u32>;
    fn set_battery_info(&self, id: u32, set: HashMap<&str, Value<'_>>) -> zbus::Result<()>;
    fn remove_battery_info(&self, id: u32, address: &str, uuid: &str) -> zbus::Result<()>;
}

struct ProviderCallback {
    refresh: UnboundedSender<()>,
}

#[interface(name = "org.chromium.bluetooth.BatteryProviderCallback")]
impl ProviderCallback {
    fn refresh_battery_info(&self) {
        let _ = self.refresh.send(());
    }
}

#[proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait Notifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<&str, Value<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;
    fn close_notification(&self, id: u32) -> zbus::Result<()>;
    #[zbus(signal)]
    fn action_invoked(&self, id: u32, action_key: String) -> zbus::Result<()>;
}

/// The session-bus API.
struct PhoneApi {
    phones: Phones,
    cmds: UnboundedSender<String>,
}

impl PhoneApi {
    fn send(&self, line: String) -> zbus::fdo::Result<()> {
        self.cmds.send(line).map_err(|_| zbus::fdo::Error::Failed("hands-free not available".into()))
    }
}

fn check_addr(addr: &str) -> zbus::fdo::Result<String> {
    let ok = addr.len() == 17 && addr.split(':').all(|b| b.len() == 2 && u8::from_str_radix(b, 16).is_ok());
    if ok {
        Ok(addr.to_uppercase())
    } else {
        Err(zbus::fdo::Error::InvalidArgs(format!("not an address: {addr}")))
    }
}

#[interface(name = "org.floss_desktop_user.Phone1")]
impl PhoneApi {
    /// address, connection state, audio state, battery (0..5, -1), call in
    /// progress, call setup state, caller of a ringing call.
    fn status(&self) -> Vec<(String, i32, i32, i32, i32, i32, String)> {
        let phones = self.phones.lock().unwrap();
        let mut v: Vec<_> = phones
            .iter()
            .map(|(a, p)| (a.clone(), p.connection, p.audio, p.battery, p.call, p.callsetup, p.caller.clone()))
            .collect();
        v.sort();
        v
    }
    fn answer(&self, address: &str) -> zbus::fdo::Result<()> {
        self.send(format!("answer {}", check_addr(address)?))
    }
    fn hang_up(&self, address: &str) -> zbus::fdo::Result<()> {
        self.send(format!("hangup {}", check_addr(address)?))
    }
    /// An empty number redials.
    fn dial(&self, address: &str, number: &str) -> zbus::fdo::Result<()> {
        if !number.chars().all(|c| c.is_ascii_digit() || "+*#".contains(c)) {
            return Err(zbus::fdo::Error::InvalidArgs(format!("not a phone number: {number}")));
        }
        self.send(format!("dial {} {number}", check_addr(address)?).trim_end().to_string())
    }
    fn send_dtmf(&self, address: &str, digits: &str) -> zbus::fdo::Result<()> {
        let a = check_addr(address)?;
        for c in digits.chars() {
            if !(c.is_ascii_digit() || "*#ABCD".contains(c)) {
                return Err(zbus::fdo::Error::InvalidArgs(format!("not a DTMF code: {c}")));
            }
            self.send(format!("dtmf {a} {c}"))?;
        }
        Ok(())
    }
    /// Moves the call's audio to this machine (true) or back to the phone.
    fn set_audio(&self, address: &str, here: bool) -> zbus::fdo::Result<()> {
        self.send(format!("audio {} {}", check_addr(address)?, if here { "on" } else { "off" }))
    }
}

/// The phone's name as the desktop shows it.
async fn name_of(addr: &str) -> String {
    crate::phone::name_of(addr).await.unwrap_or_else(|| addr.to_string())
}

fn notifications_enabled() -> bool {
    !std::env::var("FLOSS_DESKTOP_USER_CALL_NOTIFICATIONS")
        .is_ok_and(|v| matches!(v.to_lowercase().as_str(), "0" | "off" | "no"))
}

pub async fn run(cmd: pipewire::channel::Sender<Cmd>, link: crate::obex::Link) {
    let phones: Phones = Arc::default();
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<String>();
    let (notify_tx, notify_rx) = mpsc::unbounded_channel::<NotifyMsg>();

    // The session bus is optional: without it, calls still work.
    match Connection::session().await {
        Ok(session) => {
            let api = PhoneApi { phones: phones.clone(), cmds: cmd_tx.clone() };
            if let Err(e) = session.object_server().at(PHONE_PATH, api).await {
                log::warn!("phone API: {e}");
            } else if let Err(e) = session.request_name("org.floss_desktop_user").await {
                log::warn!("phone API: bus name: {e}");
            }
            if notifications_enabled() {
                tokio::spawn(notifications(session, notify_rx, cmd_tx.clone()));
            } else {
                log::info!("call notifications off");
            }
        }
        Err(e) => log::warn!("no session bus, no call notifications: {e}"),
    }
    let battery = Battery::new().await;

    loop {
        let sock = match UnixStream::connect(SOCKET).await {
            Ok(s) => s,
            Err(_) => {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        log::info!("hands-free: connected to Floss' HF client");
        if let Some(b) = &battery {
            b.register().await;
        }
        let (rd, mut wr) = sock.into_split();
        let mut lines = BufReader::new(rd).lines();
        let mut calls: HashMap<String, Sco> = HashMap::new();
        loop {
            tokio::select! {
                line = lines.next_line() => {
                    let Ok(Some(line)) = line else { break };
                    let Some(ev) = parse(&line) else {
                        log::warn!("hands-free: bad line {line:?}");
                        continue;
                    };
                    handle(ev, &phones, &mut calls, &cmd, &notify_tx, battery.as_deref(), &link).await;
                }
                Some(c) = cmd_rx.recv() => {
                    log::info!("hands-free: {c}");
                    if wr.write_all(format!("{c}\n").as_bytes()).await.is_err() {
                        break;
                    }
                }
            }
        }
        log::info!("hands-free: Floss' HF client went away");
        for (addr, sco) in calls.drain() {
            sco.stop();
            let _ = cmd.send(Cmd::CallStop { addr });
        }
        let gone: Vec<String> = phones.lock().unwrap().drain().map(|(a, _)| a).collect();
        for a in gone {
            link.disconnected(&a);
            let _ = notify_tx.send(NotifyMsg::Clear { addr: a });
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn handle(
    ev: Event,
    phones: &Phones,
    calls: &mut HashMap<String, Sco>,
    cmd: &pipewire::channel::Sender<Cmd>,
    notify: &UnboundedSender<NotifyMsg>,
    battery: Option<&Battery>,
    link: &crate::obex::Link,
) {
    // The caller as the notification shows them: with the name from the
    // phone's phonebook, if we have it.
    let shown = |number: String| match link.name_for(&number) {
        Some(name) if !number.is_empty() => format!("{name} ({number})"),
        _ => number,
    };
    match ev {
        Event::Hello | Event::Other => {}
        Event::Connection { addr, state } => {
            if state == 0 {
                log::info!("hands-free: {addr} disconnected");
                link.disconnected(&addr);
                phones.lock().unwrap().remove(&addr);
                if let Some(sco) = calls.remove(&addr) {
                    sco.stop();
                    let _ = cmd.send(Cmd::CallStop { addr: addr.clone() });
                }
                let _ = notify.send(NotifyMsg::Clear { addr: addr.clone() });
                if let Some(b) = battery {
                    b.remove(&addr).await;
                }
            } else {
                if state == 3 {
                    log::info!("hands-free: {addr} connected (service level)");
                    link.connected(&addr);
                }
                phones.lock().unwrap().entry(addr).or_default().connection = state;
            }
        }
        Event::Battery { addr, level } => {
            log::info!("hands-free: {addr} battery {level}/5");
            phones.lock().unwrap().entry(addr.clone()).or_default().battery = level;
            if let Some(b) = battery {
                b.set(&addr, level).await;
            }
        }
        Event::Call { addr, on } => {
            phones.lock().unwrap().entry(addr.clone()).or_default().call = on;
            log::info!("hands-free: {addr} {}", if on == 1 { "call in progress" } else { "no call" });
        }
        Event::CallSetup { addr, state } => {
            let caller = {
                let mut p = phones.lock().unwrap();
                let e = p.entry(addr.clone()).or_default();
                e.callsetup = state;
                if state == 0 {
                    e.caller.clear();
                }
                e.caller.clone()
            };
            log::info!("hands-free: {addr} call setup {state}");
            if state == 1 {
                let name = name_of(&addr).await;
                let _ = notify.send(NotifyMsg::Incoming { addr, phone: name, caller: shown(caller) });
            } else {
                let _ = notify.send(NotifyMsg::Clear { addr });
            }
        }
        Event::Clip { addr, number } => {
            log::info!("hands-free: {addr} call from {number:?}");
            let ringing = {
                let mut p = phones.lock().unwrap();
                let e = p.entry(addr.clone()).or_default();
                e.caller = number.clone();
                e.callsetup == 1
            };
            if ringing {
                let name = name_of(&addr).await;
                let _ = notify.send(NotifyMsg::Incoming { addr, phone: name, caller: shown(number) });
            }
        }
        Event::Ring { addr } => log::debug!("hands-free: {addr} rings"),
        Event::Audio { addr, state } => {
            phones.lock().unwrap().entry(addr.clone()).or_default().audio = state;
            match audio_rate(state) {
                Some(rate) => {
                    if calls.contains_key(&addr) {
                        return;
                    }
                    match start_call(&addr, rate, cmd).await {
                        Ok(sco) => {
                            calls.insert(addr, sco);
                        }
                        Err(e) => log::warn!("hands-free: {addr}: call audio: {e}"),
                    }
                }
                None if state == 0 => {
                    if let Some(sco) = calls.remove(&addr) {
                        log::info!("hands-free: {addr}: call audio ended");
                        sco.stop();
                        let _ = cmd.send(Cmd::CallStop { addr });
                    }
                }
                None => {}
            }
        }
    }
}

/// Caller -> playback stream, default microphone -> phone.
async fn start_call(
    addr: &str,
    rate: u32,
    cmd: &pipewire::channel::Sender<Cmd>,
) -> Result<Sco, Box<dyn std::error::Error + Send + Sync>> {
    let sock = connect_retry(SCO_SOCKET).await?;
    // Caller's voice at MIC_RATE mono (the SCO thread resamples to it).
    let (down_p, down_c) = ringbuf::HeapRb::<u8>::new(MIC_RATE as usize * 2).split();
    // Our microphone, S16LE 44.1 kHz stereo (the SCO thread takes that).
    let (up_p, up_c) = ringbuf::HeapRb::<u8>::new(RATE as usize * FRAME).split();
    let name = name_of(addr).await;
    cmd.send(Cmd::CallStart { addr: addr.to_string(), name, down: down_c, up: up_p })
        .map_err(|_| "PipeWire loop gone")?;
    let mic: MicRing = Arc::new(Mutex::new(down_p));
    let speaker: Ring = Arc::new(Mutex::new(up_c));
    let codec = match rate {
        8_000 => "CVSD",
        16_000 => "mSBC",
        _ => "LC3-SWB",
    };
    log::info!("hands-free: {addr}: call audio up ({codec})");
    Ok(Sco::start(addr.to_string(), sock, rate, mic, speaker)?)
}

/// Floss' battery provider: the phone's level, as HFP reports it (0..5).
struct Battery {
    proxy: BatteryProviderManagerProxy<'static>,
    id: Mutex<Option<u32>>,
    levels: Mutex<HashMap<String, i32>>,
}

impl Battery {
    async fn new() -> Option<Arc<Battery>> {
        let conn = Connection::system().await.ok()?;
        let proxy = BatteryProviderManagerProxy::builder(&conn)
            .path("/org/chromium/bluetooth/hci0/battery_provider_manager")
            .ok()?
            .build()
            .await
            .ok()?;
        let b = Arc::new(Battery { proxy, id: Mutex::new(None), levels: Mutex::default() });
        let (tx, mut rx) = mpsc::unbounded_channel();
        if conn.object_server().at(PROVIDER_CB, ProviderCallback { refresh: tx }).await.is_err() {
            return None;
        }
        let me = b.clone();
        tokio::spawn(async move {
            while rx.recv().await.is_some() {
                let levels: Vec<_> = me.levels.lock().unwrap().iter().map(|(a, l)| (a.clone(), *l)).collect();
                for (a, l) in levels {
                    me.push(&a, l).await;
                }
            }
        });
        Some(b)
    }

    /// Again after every restart of btadapterd.
    async fn register(&self) {
        let path = ObjectPath::try_from(PROVIDER_CB).unwrap();
        match self.proxy.register_battery_provider(&path).await {
            Ok(id) => *self.id.lock().unwrap() = Some(id),
            Err(e) => {
                log::warn!("hands-free: battery provider: {e}");
                *self.id.lock().unwrap() = None;
            }
        }
        self.levels.lock().unwrap().clear();
    }

    async fn set(&self, addr: &str, level: i32) {
        self.levels.lock().unwrap().insert(addr.to_string(), level);
        self.push(addr, level).await;
    }

    async fn push(&self, addr: &str, level: i32) {
        let Some(id) = *self.id.lock().unwrap() else { return };
        let mut bat: HashMap<&str, Value<'_>> = HashMap::new();
        bat.insert("percentage", Value::from((level.clamp(0, 5) * 20) as u32));
        bat.insert("variant", Value::from(""));
        let mut set: HashMap<&str, Value<'_>> = HashMap::new();
        set.insert("address", Value::from(addr));
        set.insert("source_uuid", Value::from(HF_UUID));
        set.insert("source_info", Value::from("HFP"));
        set.insert("batteries", Value::from(vec![bat]));
        if let Err(e) = self.proxy.set_battery_info(id, set).await {
            log::warn!("hands-free: SetBatteryInfo: {e}");
        }
    }

    async fn remove(&self, addr: &str) {
        self.levels.lock().unwrap().remove(addr);
        let Some(id) = *self.id.lock().unwrap() else { return };
        let _ = self.proxy.remove_battery_info(id, addr, HF_UUID).await;
    }
}

enum NotifyMsg {
    Incoming { addr: String, phone: String, caller: String },
    Clear { addr: String },
}

/// Incoming calls as desktop notifications with Answer and Decline.
async fn notifications(session: Connection, mut rx: UnboundedReceiver<NotifyMsg>, cmds: UnboundedSender<String>) {
    let Ok(proxy) = NotificationsProxy::new(&session).await else { return };
    let mut shown: HashMap<String, u32> = HashMap::new();
    let mut actions = match proxy.receive_action_invoked().await {
        Ok(s) => Some(s),
        Err(e) => {
            log::debug!("notifications: {e}");
            None
        }
    };
    loop {
        tokio::select! {
            msg = rx.recv() => {
                let Some(msg) = msg else { return };
                match msg {
                    NotifyMsg::Incoming { addr, phone, caller } => {
                        let replaces = shown.get(&addr).copied().unwrap_or(0);
                        let body = if caller.is_empty() { "Unknown caller".to_string() } else { caller };
                        let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
                        hints.insert("urgency", Value::from(2u8));
                        hints.insert("resident", Value::from(true));
                        hints.insert("category", Value::from("call"));
                        let r = proxy
                            .notify(
                                "Bluetooth",
                                replaces,
                                "call-start",
                                &format!("Call on {phone}"),
                                &body,
                                &["answer", "Answer", "decline", "Decline"],
                                hints,
                                0,
                            )
                            .await;
                        match r {
                            Ok(id) => {
                                shown.insert(addr, id);
                            }
                            Err(e) => log::debug!("notification: {e}"),
                        }
                    }
                    NotifyMsg::Clear { addr } => {
                        if let Some(id) = shown.remove(&addr) {
                            let _ = proxy.close_notification(id).await;
                        }
                    }
                }
            }
            Some(sig) = async {
                match actions.as_mut() {
                    Some(a) => a.next().await,
                    None => std::future::pending().await,
                }
            } => {
                let Ok(args) = sig.args() else { continue };
                let Some(addr) = shown.iter().find(|(_, id)| **id == args.id).map(|(a, _)| a.clone()) else { continue };
                let line = match args.action_key.as_str() {
                    "answer" => format!("answer {addr}"),
                    "decline" => format!("hangup {addr}"),
                    _ => continue,
                };
                let _ = cmds.send(line);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines() {
        assert_eq!(parse("hello 1"), Some(Event::Hello));
        assert_eq!(
            parse("connection aa:bb:cc:dd:ee:ff 3 1023 127"),
            Some(Event::Connection { addr: "AA:BB:CC:DD:EE:FF".into(), state: 3 })
        );
        assert_eq!(parse("battery AA:BB:CC:DD:EE:FF 4"), Some(Event::Battery { addr: "AA:BB:CC:DD:EE:FF".into(), level: 4 }));
        assert_eq!(
            parse("clip AA:BB:CC:DD:EE:FF +49 531 123"),
            Some(Event::Clip { addr: "AA:BB:CC:DD:EE:FF".into(), number: "+49 531 123".into() })
        );
        assert_eq!(parse("ring AA:BB:CC:DD:EE:FF"), Some(Event::Ring { addr: "AA:BB:CC:DD:EE:FF".into() }));
        assert_eq!(parse("signal AA:BB:CC:DD:EE:FF 3"), Some(Event::Other));
        assert_eq!(parse("battery AA:BB:CC:DD:EE:FF x"), None);
        assert_eq!(audio_rate(3), Some(16_000));
        assert_eq!(audio_rate(1), None);
    }

    #[test]
    fn addresses() {
        assert_eq!(check_addr("aa:bb:cc:dd:ee:ff").unwrap(), "AA:BB:CC:DD:EE:FF");
        assert!(check_addr("aa:bb:cc:dd:ee").is_err());
        assert!(check_addr("aa:bb:cc:dd:ee:fg").is_err());
    }
}
