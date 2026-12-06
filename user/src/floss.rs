//! The Floss half: system bus, BluetoothMedia, the audio path.
//!
//! Facts used here (docs/floss-audio.md):
//! - Floss announces a headset with OnBluetoothAudioDeviceAdded once A2DP
//!   (and HFP/AVRCP, or their timeouts) are up, and does not repeat that for
//!   a callback registered later. Headsets already connected when we start
//!   are found through the adapter instead.
//! - One active media device at a time (SetActiveDevice).
//! - StartAudioRequest(listener fd) creates the data socket
//!   /var/run/bluetooth/audio/.a2dp_data (stack = server) and sends one
//!   status byte on the listener (1 = started).
//! - Floss forgets our callback when btadapterd restarts; we follow its bus
//!   name and register again.
//! - StartScoCall(addr, offload=false, disabled codecs, listener fd) opens
//!   the call audio; the listener gets one byte with the codec (1 CVSD,
//!   2 mSBC, 4 LC3) or 0, and the stack creates .sco_data once the SCO link
//!   is up. While a call runs, Floss refuses StartAudioRequest.
//! - AVRCP absolute volume: SetVolume(0..127) goes to the one device with
//!   AVRCP; OnAbsoluteVolumeChanged carries no address. Floss holds back a
//!   volume that comes before the headset is fully connected and delivers it
//!   right after OnBluetoothAudioDeviceAdded. HFP: SetHfpVolume(0..15, addr)
//!   and OnHfpVolumeChanged (AT+VGS), the speaker gain during calls.

use crate::card::{Offer, Profile};
use crate::latency::Flow;
use crate::pump::Pump;
use crate::sco::Sco;
use crate::volume::{self, AVRCP_MAX, HFP_MAX};
use crate::{Cmd, MicRing, Ring, Up};
use std::collections::{HashMap, HashSet};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio_stream::StreamExt;
use zbus::fdo::DBusProxy;
use zbus::names::BusName;
use zbus::zvariant::{Fd, ObjectPath, OwnedValue};
use zbus::{interface, proxy, Connection};

const FLOSS: &str = "org.chromium.bluetooth";
const CB_PATH: &str = "/org/floss_desktop_user/media";
const DATA_SOCKET: &str = "/var/run/bluetooth/audio/.a2dp_data";
const SCO_SOCKET: &str = "/var/run/bluetooth/audio/.sco_data";
/// After a call ended on the headset's side (or failed to start), wait this
/// long before starting another for the same recording.
const SCO_RETRY: Duration = Duration::from_secs(10);
/// How long Floss takes to switch a headset to another codec (close and
/// reopen the stream; ~0.1 s on the P40i).
const RECONFIGURE: Duration = Duration::from_secs(1);

type Res<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
type Dict = HashMap<String, OwnedValue>;

#[proxy(
    interface = "org.chromium.bluetooth.Manager",
    default_service = "org.chromium.bluetooth.Manager",
    default_path = "/org/chromium/bluetooth/Manager"
)]
trait Manager {
    fn get_available_adapters(&self) -> zbus::Result<Vec<Dict>>;
}

#[proxy(interface = "org.chromium.bluetooth.Bluetooth", default_service = "org.chromium.bluetooth")]
trait Adapter {
    fn get_bonded_devices(&self) -> zbus::Result<Vec<Dict>>;
    fn get_remote_connected(&self, device: Dict) -> zbus::Result<bool>;
    fn get_remote_uuids(&self, device: Dict) -> zbus::Result<Vec<Vec<u8>>>;
    fn get_remote_alias(&self, device: Dict) -> zbus::Result<String>;
    fn get_remote_name(&self, device: Dict) -> zbus::Result<String>;
}

#[proxy(interface = "org.chromium.bluetooth.BluetoothMedia", default_service = "org.chromium.bluetooth")]
trait Media {
    fn register_callback(&self, cb: &ObjectPath<'_>) -> zbus::Result<bool>;
    fn initialize(&self) -> zbus::Result<bool>;
    fn is_initialized(&self) -> zbus::Result<bool>;
    fn set_active_device(&self, address: &str) -> zbus::Result<()>;
    fn start_audio_request(&self, listener: Fd<'_>) -> zbus::Result<bool>;
    fn stop_audio_request(&self, listener: Fd<'_>) -> zbus::Result<()>;
    fn set_hfp_active_device(&self, address: &str) -> zbus::Result<()>;
    fn start_sco_call(&self, address: &str, sco_offload: bool, disabled_codecs: i32, listener: Fd<'_>) -> zbus::Result<bool>;
    fn stop_sco_call(&self, address: &str, listener: Fd<'_>) -> zbus::Result<()>;
    fn set_volume(&self, volume: u8) -> zbus::Result<()>;
    fn set_hfp_volume(&self, volume: u8, address: &str) -> zbus::Result<()>;
    #[zbus(name = "GetPresentationPosition")]
    fn get_presentation_position(&self) -> zbus::Result<Dict>;
    fn set_audio_config(&self, address: &str, codec_type: u32, sample_rate: i32, bits_per_sample: i32, channel_mode: i32)
        -> zbus::Result<bool>;
}

enum Note {
    Added { addr: String, name: String, hfp: bool, hw_volume: bool },
    Removed(String),
    AbsVolumeSupported(bool),
    AbsVolume(u8),
    HfpVolume { addr: String, volume: u8 },
}

struct Callback {
    tx: UnboundedSender<Note>,
}

fn dict_str(d: &Dict, key: &str) -> Option<String> {
    d.get(key).and_then(|v| String::try_from(v.try_clone().ok()?).ok())
}

#[interface(name = "org.chromium.bluetooth.BluetoothMediaCallback")]
impl Callback {
    fn on_bluetooth_audio_device_added(&self, device: Dict) {
        let Some(addr) = dict_str(&device, "address") else { return };
        let name = dict_str(&device, "name").unwrap_or_default();
        // HfpCodecFormat bits; 0 when the headset has no HFP.
        let hfp = device.get("hfp_cap").and_then(|v| i32::try_from(v).ok()).unwrap_or(0) != 0;
        let hw_volume = device.get("absolute_volume").and_then(|v| bool::try_from(v).ok()).unwrap_or(false);
        log::info!("headset ready: {addr} ({name}){}", if hfp { ", with microphone" } else { "" });
        let _ = self.tx.send(Note::Added { addr: addr.to_uppercase(), name, hfp, hw_volume });
    }
    fn on_bluetooth_audio_device_removed(&self, addr: String) {
        log::info!("headset gone: {addr}");
        let _ = self.tx.send(Note::Removed(addr.to_uppercase()));
    }
    fn on_absolute_volume_supported_changed(&self, supported: bool) {
        log::debug!("absolute volume supported: {supported}");
        let _ = self.tx.send(Note::AbsVolumeSupported(supported));
    }
    fn on_absolute_volume_changed(&self, volume: u8) {
        log::debug!("absolute volume: {volume}");
        let _ = self.tx.send(Note::AbsVolume(volume));
    }
    fn on_hfp_volume_changed(&self, volume: u8, addr: String) {
        log::debug!("HFP volume {addr}: {volume}");
        let _ = self.tx.send(Note::HfpVolume { addr: addr.to_uppercase(), volume });
    }
    fn on_hfp_audio_disconnected(&self, addr: String) {
        // Comes for every end of call, ours included; the SCO thread notices
        // on its own when the socket closes.
        log::debug!("{addr}: Floss reports call audio disconnected");
    }
}

/// A 16-bit Bluetooth UUID on the base UUID.
fn is_uuid16(uuid: &[u8], short: u16) -> bool {
    const BASE: [u8; 12] = [0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0x80, 0x5f, 0x9b, 0x34, 0xfb];
    let [hi, lo] = short.to_be_bytes();
    uuid.len() == 16 && uuid[..4] == [0, 0, hi, lo] && uuid[4..] == BASE
}
const AUDIO_SINK: u16 = 0x110b;
const HANDSFREE: u16 = 0x111e;

/// The sample buffers of a headset's nodes.
struct Rings {
    speaker: Ring,
    mic: Option<MicRing>,
    flow: Arc<Flow>,
}

/// A headset's hardware volume.
#[derive(Default)]
struct HwVolume {
    hfp: bool,
    /// It takes AVRCP absolute volume: the sink's volume is the headset's.
    on: bool,
    /// The last step sent or reported, so echoes are not sent again.
    avrcp: Option<u8>,
    hfp_step: Option<u8>,
}

/// What a headset's audio path is doing right now.
enum Active {
    /// Music: A2DP, the pump feeds Floss from the sink.
    A2dp { addr: String, pump: Pump, _status: tokio::net::UnixStream },
    /// A call: SCO, both directions.
    Sco { addr: String, sco: Sco, _status: tokio::net::UnixStream },
}

impl Active {
    fn addr(&self) -> &str {
        match self {
            Active::A2dp { addr, .. } | Active::Sco { addr, .. } => addr,
        }
    }
    fn alive(&self) -> bool {
        match self {
            Active::A2dp { pump, .. } => pump.alive(),
            Active::Sco { sco, .. } => sco.alive(),
        }
    }
}

#[derive(PartialEq, Debug)]
enum Want {
    Idle,
    A2dp(String),
    Sco(String),
}

struct Bridge {
    conn: Connection,
    cmd: pipewire::channel::Sender<Cmd>,
    media: Option<MediaProxy<'static>>,
    sinks: HashSet<String>,
    volumes: HashMap<String, HwVolume>,
    remembered: volume::Remembered,
    rings: HashMap<String, Rings>,
    /// The headset whose sink plays, and the one whose mic records.
    playing: Option<String>,
    recording: Option<String>,
    /// No new call before this (the last one ended or failed).
    sco_retry_at: Option<Instant>,
    /// Headsets Floss is switching to another codec, and until when: a
    /// stream start meanwhile is lost (btif_av drops START in RECONFIGURING).
    reconfiguring: HashMap<String, Instant>,
    active: Option<Active>,
    /// Headsets that took AAC, and the A2DP codec each one has now.
    aac: HashSet<String>,
    codec: HashMap<String, Profile>,
    /// Profiles chosen on the headset's PipeWire device: they override the
    /// automatic choice (music over A2DP, a call when the mic records).
    pins: HashMap<String, Profile>,
    /// What each device was last told (offer, active profile, save).
    reported: HashMap<String, (Offer, Profile, bool)>,
}

/// The index of the enabled adapter (btmanagerd's view).
pub(crate) async fn enabled_hci(conn: &Connection) -> Res<i32> {
    let mgr = ManagerProxy::new(conn).await?;
    Ok(mgr
        .get_available_adapters()
        .await?
        .iter()
        .find(|a| a.get("enabled").and_then(|v| bool::try_from(v).ok()).unwrap_or(false))
        .and_then(|a| a.get("hci_interface").and_then(|v| i32::try_from(v).ok()))
        .ok_or("no enabled adapter")?)
}

pub async fn run(cmd: pipewire::channel::Sender<Cmd>, mut up: UnboundedReceiver<Up>) -> Res {
    let conn = Connection::system().await?;
    let (tx, mut notes) = mpsc::unbounded_channel();
    conn.object_server().at(CB_PATH, Callback { tx }).await?;

    let dbus = DBusProxy::new(&conn).await?;
    let mut owners = dbus.receive_name_owner_changed_with_args(&[(0, FLOSS)]).await?;
    let mut b = Bridge {
        conn,
        cmd,
        media: None,
        sinks: HashSet::new(),
        volumes: HashMap::new(),
        remembered: volume::Remembered::load(),
        rings: HashMap::new(),
        playing: None,
        recording: None,
        sco_retry_at: None,
        reconfiguring: HashMap::new(),
        active: None,
        aac: HashSet::new(),
        codec: HashMap::new(),
        pins: HashMap::new(),
        reported: HashMap::new(),
    };

    if dbus.name_has_owner(BusName::try_from(FLOSS)?).await? {
        b.attach().await;
    } else {
        log::info!("waiting for btadapterd ({FLOSS} on the system bus)");
    }

    let mut watchdog = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = watchdog.tick() => {
                b.check_active().await;
                b.reconcile().await;
            }
            Some(sig) = owners.next() => {
                let args = sig.args()?;
                // The name we found at startup, announced once more.
                if args.old_owner().is_none() && args.new_owner().is_some() && b.media.is_some() {
                    continue;
                }
                b.detach().await;
                if args.new_owner().is_some() {
                    b.attach().await;
                } else {
                    log::info!("btadapterd left the bus");
                }
            }
            Some(n) = notes.recv() => match n {
                Note::Added { addr, name, hfp, hw_volume } => {
                    b.add(addr.clone(), name, hfp, hw_volume);
                    b.prefer_codec(&addr).await;
                    b.make_active(&addr).await;
                    b.publish();
                }
                Note::Removed(addr) => b.remove(&addr).await,
                Note::AbsVolumeSupported(on) => b.abs_volume_supported(on),
                Note::AbsVolume(step) => b.abs_volume(step),
                Note::HfpVolume { addr, volume } => b.hfp_volume(&addr, volume),
            },
            Some(u) = up.recv() => {
                match u {
                    Up::Nodes { addr, speaker, mic, flow } => {
                        b.rings.insert(addr, Rings { speaker, mic, flow });
                    }
                    Up::Play { addr } => b.playing = Some(addr),
                    Up::Idle { addr } => {
                        if b.playing.as_deref() == Some(&addr) {
                            b.playing = None;
                        }
                    }
                    Up::MicOn { addr } => {
                        b.recording = Some(addr);
                        b.sco_retry_at = None;
                    }
                    Up::MicOff { addr } => {
                        if b.recording.as_deref() == Some(&addr) {
                            b.recording = None;
                        }
                    }
                    Up::Volume { addr, linear } => {
                        b.sink_volume(&addr, linear).await;
                        continue;
                    }
                    Up::Profile { addr, profile, save } => b.choose(&addr, profile, save).await,
                }
                b.reconcile().await;
            }
            else => return Ok(()),
        }
    }
}

impl Bridge {
    /// btadapterd is (back) on the bus: register, initialize media, pick up
    /// headsets that are already connected. btadapterd takes the name before
    /// all its objects exist, hence the retries.
    async fn attach(&mut self) {
        for attempt in 0..20 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            match self.try_attach().await {
                Ok(()) => return,
                Err(e) => log::debug!("attach attempt {attempt}: {e}"),
            }
        }
        log::warn!("could not register with Floss' media service; waiting for btadapterd to restart");
    }

    async fn try_attach(&mut self) -> Res {
        let hci = enabled_hci(&self.conn).await?;

        let media = MediaProxy::builder(&self.conn)
            .path(format!("/org/chromium/bluetooth/hci{hci}/media"))?
            .build()
            .await?;
        if !media.register_callback(&ObjectPath::try_from(CB_PATH)?).await? {
            return Err("RegisterCallback refused".into());
        }
        if !media.is_initialized().await? {
            media.initialize().await?;
            log::info!("initialized Floss media (A2DP, AVRCP, HFP) on hci{hci}");
        }
        log::info!("registered with Floss media on hci{hci}");
        self.media = Some(media);

        let adapter = AdapterProxy::builder(&self.conn)
            .path(format!("/org/chromium/bluetooth/hci{hci}/adapter"))?
            .build()
            .await?;
        for dev in adapter.get_bonded_devices().await.unwrap_or_default() {
            let Some(addr) = dict_str(&dev, "address") else { continue };
            let connected = adapter.get_remote_connected(clone(&dev)).await.unwrap_or(false);
            let uuids = adapter.get_remote_uuids(clone(&dev)).await.unwrap_or_default();
            let sink = uuids.iter().any(|u| is_uuid16(u, AUDIO_SINK));
            let hfp = uuids.iter().any(|u| is_uuid16(u, HANDSFREE));
            if connected && sink {
                // Floss' alias is empty unless one was set; then the name.
                let mut name = adapter.get_remote_alias(clone(&dev)).await.unwrap_or_default();
                if name.is_empty() {
                    name = adapter.get_remote_name(clone(&dev)).await.unwrap_or_default();
                }
                if name.is_empty() {
                    name = dict_str(&dev, "name").unwrap_or_default();
                }
                // Floss does not say whether it takes absolute volume; we
                // may know from an earlier connection, else its first report
                // shows.
                let hw_volume = self.remembered.contains(&addr);
                log::info!("headset already connected: {addr} ({name})");
                self.add(addr.to_uppercase(), name, hfp, hw_volume);
                self.prefer_codec(&addr.to_uppercase()).await;
                self.make_active(&addr.to_uppercase()).await;
            }
        }
        Ok(())
    }

    async fn detach(&mut self) {
        if self.media.is_none() && self.sinks.is_empty() {
            return;
        }
        if let Some(a) = self.active.take() {
            join(a).await;
        }
        self.media = None;
        self.sinks.clear();
        self.volumes.clear();
        self.rings.clear();
        self.aac.clear();
        self.codec.clear();
        self.pins.clear();
        self.reported.clear();
        self.playing = None;
        self.recording = None;
        let _ = self.cmd.send(Cmd::Clear);
    }

    fn add(&mut self, addr: String, name: String, hfp: bool, hw_volume: bool) {
        if self.sinks.insert(addr.clone()) {
            if hw_volume {
                self.remembered.set(&addr, true);
            }
            self.volumes.insert(addr.clone(), HwVolume { hfp, on: hw_volume, ..Default::default() });
            let _ = self.cmd.send(Cmd::Add { addr, name, hfp, hw_volume });
        }
    }

    /// Asks Floss for AAC where the headset has it: Floss offers only SBC
    /// unless its client picks a codec. Always 44.1 kHz, 16 bit, stereo, the
    /// PCM the sink delivers; Floss refuses what the headset cannot take.
    /// FLOSS_DESKTOP_USER_CODEC=sbc keeps SBC.
    async fn prefer_codec(&mut self, addr: &str) {
        if std::env::var("FLOSS_DESKTOP_USER_CODEC").is_ok_and(|c| c.eq_ignore_ascii_case("sbc")) {
            return;
        }
        let Some(media) = &self.media else { return };
        // topshim: A2dpCodecIndex::SrcAac, RATE_44100, SAMPLE_16, MODE_STEREO.
        match media.set_audio_config(addr, 1, 0x01, 0x01, 0x02).await {
            Ok(true) => {
                log::info!("{addr}: asked for AAC");
                self.reconfiguring.insert(addr.to_string(), Instant::now() + RECONFIGURE);
                self.aac.insert(addr.to_string());
                self.codec.insert(addr.to_string(), Profile::A2dpAac);
            }
            Ok(false) => log::info!("{addr}: no AAC at 44.1 kHz, staying with SBC"),
            Err(e) => log::debug!("{addr}: SetAudioConfig: {e}"),
        }
    }

    /// Switches the headset's A2DP codec (SBC or AAC), stopping its stream
    /// first; reconcile starts it again once Floss has reconfigured.
    async fn set_codec(&mut self, addr: &str, p: Profile) {
        let have = self.codec.get(addr).copied().unwrap_or(Profile::A2dpSbc);
        if have == p || (p == Profile::A2dpAac && !self.aac.contains(addr)) {
            return;
        }
        if matches!(&self.active, Some(Active::A2dp { addr: a, .. }) if a == addr) {
            self.stop().await;
        }
        let Some(media) = &self.media else { return };
        // topshim: A2dpCodecIndex SrcSbc 0, SrcAac 1; 44.1 kHz, 16 bit, stereo.
        let index = if p == Profile::A2dpAac { 1 } else { 0 };
        match media.set_audio_config(addr, index, 0x01, 0x01, 0x02).await {
            Ok(true) => {
                log::info!("{addr}: switching to {}", p.description());
                self.reconfiguring.insert(addr.to_string(), Instant::now() + RECONFIGURE);
                self.codec.insert(addr.to_string(), p);
            }
            Ok(false) => log::warn!("{addr}: Floss refused {}", p.description()),
            Err(e) => log::warn!("{addr}: SetAudioConfig: {e}"),
        }
    }

    /// A profile chosen on the headset's PipeWire device. A user's choice
    /// (`save`) stays until the next one; the session manager's choice of
    /// an A2DP profile only picks the codec and leaves switching automatic.
    async fn choose(&mut self, addr: &str, p: Profile, save: bool) {
        if !self.sinks.contains(addr) {
            return;
        }
        if !save && p.is_a2dp() {
            self.pins.remove(addr);
        } else {
            self.pins.insert(addr.to_string(), p);
        }
        if p.is_a2dp() {
            self.set_codec(addr, p).await;
        }
        self.reconcile().await;
    }

    /// The profile a headset's device shows now.
    fn profile_of(&self, addr: &str) -> (Profile, bool) {
        let pin = self.pins.get(addr).copied();
        let active = match (&self.active, pin) {
            (Some(Active::Sco { addr: a, .. }), _) if a == addr => Profile::Hfp,
            (_, Some(Profile::Off)) => Profile::Off,
            (_, Some(Profile::Hfp)) => Profile::Hfp,
            _ => self.codec.get(addr).copied().unwrap_or(Profile::A2dpSbc),
        };
        (active, pin == Some(active))
    }

    /// Tells each headset's device what it offers and which profile is on.
    fn publish(&mut self) {
        for addr in self.sinks.clone() {
            let offer = Offer { aac: self.aac.contains(&addr), hfp: self.volumes.get(&addr).is_some_and(|v| v.hfp) };
            let (active, save) = self.profile_of(&addr);
            let now = (offer, active, save);
            if self.reported.get(&addr) != Some(&now) {
                self.reported.insert(addr.clone(), now);
                let _ = self.cmd.send(Cmd::Profile { addr, offer, active, save });
            }
        }
    }

    /// Makes a new headset Floss' active media device unless another one
    /// plays: Floss passes on the headset's volume buttons only for the
    /// active device.
    async fn make_active(&self, addr: &str) {
        if self.active.is_some() {
            return;
        }
        let Some(media) = &self.media else { return };
        if let Err(e) = media.set_active_device(addr).await {
            log::debug!("{addr}: SetActiveDevice: {e}");
        }
    }

    /// The headset Floss' address-less AVRCP volume callbacks are about:
    /// Floss keeps one media device connected, so the only one we have, else
    /// the one in use.
    fn avrcp_headset(&self) -> Option<String> {
        if self.sinks.len() == 1 {
            return self.sinks.iter().next().cloned();
        }
        self.active.as_ref().map(|a| a.addr().to_string()).or_else(|| self.playing.clone())
    }

    fn set_hw_volume(&mut self, addr: &str, on: bool) {
        let Some(v) = self.volumes.get_mut(addr) else { return };
        if v.on != on {
            v.on = on;
            self.remembered.set(addr, on);
            v.avrcp = None;
            v.hfp_step = None;
            let _ = self.cmd.send(Cmd::HwVolume { addr: addr.to_string(), on });
        }
    }

    fn abs_volume_supported(&mut self, on: bool) {
        if let Some(addr) = self.avrcp_headset() {
            self.set_hw_volume(&addr, on);
        }
    }

    /// The headset reports its AVRCP volume (its buttons, or right after
    /// connecting). A report also proves it supports absolute volume, which
    /// we cannot ask Floss for a headset that was connected before we started.
    fn abs_volume(&mut self, step: u8) {
        let Some(addr) = self.avrcp_headset() else {
            log::debug!("absolute volume {step} for no headset of ours");
            return;
        };
        self.set_hw_volume(&addr, true);
        let Some(v) = self.volumes.get_mut(&addr) else { return };
        // The headset confirming what we sent: the slider is right already
        // (and may have moved on).
        if v.avrcp == Some(step) {
            return;
        }
        log::info!("{addr}: headset volume {step}/{AVRCP_MAX}");
        v.avrcp = Some(step);
        let linear = volume::from_hw(step, AVRCP_MAX);
        v.hfp_step = Some(volume::to_hw(linear, HFP_MAX));
        let _ = self.cmd.send(Cmd::Volume { addr, linear });
    }

    /// The headset reports its HFP speaker gain. That is the volume only
    /// during a call; at other times AVRCP has the say.
    fn hfp_volume(&mut self, addr: &str, step: u8) {
        let in_call = matches!(&self.active, Some(Active::Sco { addr: a, .. }) if a == addr);
        let Some(v) = self.volumes.get_mut(addr) else { return };
        v.hfp_step = Some(step);
        if !(v.on && in_call) {
            return;
        }
        log::info!("{addr}: call volume {step}/{HFP_MAX}");
        let linear = volume::from_hw(step, HFP_MAX);
        v.avrcp = Some(volume::to_hw(linear, AVRCP_MAX));
        let _ = self.cmd.send(Cmd::Volume { addr: addr.to_string(), linear });
    }

    /// A volume control changed the sink's volume: pass it to the headset,
    /// for music and calls alike.
    async fn sink_volume(&mut self, addr: &str, linear: f32) {
        let Some(media) = &self.media else { return };
        let Some(v) = self.volumes.get_mut(addr) else { return };
        if !v.on {
            return;
        }
        let step = volume::to_hw(linear, AVRCP_MAX);
        if v.avrcp != Some(step) {
            v.avrcp = Some(step);
            log::debug!("{addr}: SetVolume {step}");
            if let Err(e) = media.set_volume(step).await {
                log::warn!("{addr}: SetVolume: {e}");
            }
        }
        let step = volume::to_hw(linear, HFP_MAX);
        if v.hfp && v.hfp_step != Some(step) {
            v.hfp_step = Some(step);
            log::debug!("{addr}: SetHfpVolume {step}");
            if let Err(e) = media.set_hfp_volume(step, addr).await {
                log::warn!("{addr}: SetHfpVolume: {e}");
            }
        }
    }

    async fn remove(&mut self, addr: &str) {
        if self.active.as_ref().is_some_and(|a| a.addr() == addr) {
            self.stop().await;
        }
        if self.playing.as_deref() == Some(addr) {
            self.playing = None;
        }
        if self.recording.as_deref() == Some(addr) {
            self.recording = None;
        }
        self.rings.remove(addr);
        self.volumes.remove(addr);
        self.aac.remove(addr);
        self.codec.remove(addr);
        self.pins.remove(addr);
        self.reported.remove(addr);
        if self.sinks.remove(addr) {
            let _ = self.cmd.send(Cmd::Remove(addr.to_string()));
        }
    }

    /// A call wins over music: while something records from a headset's
    /// microphone, its audio runs over SCO (and what plays to its sink goes
    /// there too).
    /// A profile chosen on the device overrides this: HFP runs a call
    /// while anything plays or records, A2DP never starts one, Off is
    /// silent.
    fn want(&self) -> Want {
        let may_call = |a: &String| {
            self.rings.get(a).is_some_and(|r| r.mic.is_some()) && self.sco_retry_at.is_none_or(|t| Instant::now() >= t)
        };
        if let Some(a) = &self.recording {
            let pin = self.pins.get(a);
            if matches!(pin, None | Some(Profile::Hfp)) && may_call(a) {
                return Want::Sco(a.clone());
            }
        }
        match &self.playing {
            Some(a) if self.rings.contains_key(a) => match self.pins.get(a) {
                Some(Profile::Off) => Want::Idle,
                Some(Profile::Hfp) if may_call(a) => Want::Sco(a.clone()),
                Some(Profile::Hfp) => Want::Idle,
                _ => Want::A2dp(a.clone()),
            },
            _ => Want::Idle,
        }
    }

    /// Brings the audio path to what PipeWire asks for, and tells the
    /// devices.
    async fn reconcile(&mut self) {
        self.reconcile_path().await;
        self.publish();
    }

    async fn reconcile_path(&mut self) {
        let want = self.want();
        let have = match &self.active {
            None => Want::Idle,
            Some(Active::A2dp { addr, .. }) => Want::A2dp(addr.clone()),
            Some(Active::Sco { addr, .. }) => Want::Sco(addr.clone()),
        };
        if want == have {
            return;
        }
        self.stop().await;
        let r = match &want {
            Want::Idle => return,
            Want::A2dp(addr) => self.start_a2dp(addr).await,
            Want::Sco(addr) => self.start_sco(addr).await,
        };
        match r {
            Ok(a) => self.active = Some(a),
            Err(e) => {
                if let Want::Sco(addr) = &want {
                    log::error!("{addr}: could not start call audio: {e}");
                    self.sco_retry_at = Some(Instant::now() + SCO_RETRY);
                } else if let Want::A2dp(addr) = &want {
                    log::error!("{addr}: could not start audio: {e}");
                }
            }
        }
    }

    async fn start_a2dp(&mut self, addr: &str) -> Res<Active> {
        let rings = self.rings.get(addr).ok_or("no sink")?;
        let (ring, flow) = (rings.speaker.clone(), rings.flow.clone());
        if let Some(until) = self.reconfiguring.remove(addr) {
            tokio::time::sleep_until(until.into()).await;
        }
        let media = self.media.as_ref().ok_or("Floss media not available")?;
        media.set_active_device(addr).await?;

        // Right after the headset connected, or a call ended, A2DP may not be
        // ready to start.
        let mut status = None;
        for attempt in 0..10 {
            let (mine, theirs) = UnixStream::pair()?;
            let theirs: OwnedFd = theirs.into();
            if media.start_audio_request(Fd::from(&theirs)).await? {
                status = Some(mine);
                break;
            }
            log::debug!("{addr}: StartAudioRequest refused (attempt {attempt})");
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        let mut status = status_stream(status.ok_or("StartAudioRequest refused")?)?;

        let sock = connect_retry(DATA_SOCKET).await?;
        match read_status(&mut status, Duration::from_secs(3)).await {
            Some(1) => log::info!("{addr}: playing"),
            Some(b) => log::warn!("{addr}: Floss reports stream status {b}"),
            None => log::warn!("{addr}: no stream status from Floss within 3 s; playing anyway"),
        }
        let pump = Pump::start(addr.to_string(), sock, ring, flow)?;
        Ok(Active::A2dp { addr: addr.to_string(), pump, _status: status })
    }

    async fn start_sco(&mut self, addr: &str) -> Res<Active> {
        let rings = self.rings.get(addr).ok_or("no nodes")?;
        let (speaker, mic) = (rings.speaker.clone(), rings.mic.clone().ok_or("no microphone")?);
        let media = self.media.as_ref().ok_or("Floss media not available")?;
        if let Err(e) = media.set_hfp_active_device(addr).await {
            log::debug!("{addr}: SetHfpActiveDevice: {e}");
        }
        let (mine, theirs) = UnixStream::pair()?;
        let theirs: OwnedFd = theirs.into();
        // HfpCodecBitId mask of codecs not to use (2 mSBC, 4 LC3); for
        // comparing codecs, e.g. FLOSS_DESKTOP_USER_SCO_DISABLED_CODECS=6 for CVSD.
        let disabled = std::env::var("FLOSS_DESKTOP_USER_SCO_DISABLED_CODECS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        if !media.start_sco_call(addr, false, disabled, Fd::from(&theirs)).await? {
            return Err("StartScoCall refused".into());
        }
        let mut status = status_stream(mine)?;
        let byte = read_status(&mut status, Duration::from_secs(5)).await;
        let rate = match byte {
            Some(1) => 8_000,
            Some(2) => 16_000,
            Some(4) => 32_000,
            _ => {
                // Call it off, or Floss stays half way into the call: its
                // next SetActiveDevice for A2DP then waits for the call and
                // blocks Floss' whole media interface (seen on the P40i).
                let (_mine, theirs) = UnixStream::pair()?;
                let theirs: OwnedFd = theirs.into();
                if let Err(e) = media.stop_sco_call(addr, Fd::from(&theirs)).await {
                    log::warn!("{addr}: StopScoCall after a failed start: {e}");
                }
                return Err(match byte {
                    Some(b) => format!("SCO did not come up (status {b})"),
                    None => "no SCO status from Floss within 5 s".to_string(),
                }
                .into());
            }
        };
        let codec = match rate {
            8_000 => "CVSD",
            16_000 => "mSBC",
            _ => "LC3-SWB",
        };
        log::info!("{addr}: call audio up ({codec})");
        let sock = connect_retry(SCO_SOCKET).await?;
        let sco = Sco::start(addr.to_string(), sock, rate, mic, speaker)?;
        Ok(Active::Sco { addr: addr.to_string(), sco, _status: status })
    }

    /// Floss ended a stream on its own while PipeWire still wants it. Music
    /// starts again at once (the headset may have suspended it); a call
    /// that the headset ended is not forced back up right away.
    async fn check_active(&mut self) {
        let Some(a) = &self.active else { return };
        if a.alive() {
            if let Active::A2dp { addr, .. } = a {
                self.poll_delay_report(addr).await;
            }
            return;
        }
        match a {
            Active::A2dp { addr, .. } => log::info!("{addr}: Floss ended the stream; restarting it"),
            Active::Sco { addr, .. } => {
                log::info!("{addr}: the call audio ended; trying again in {} s", SCO_RETRY.as_secs());
                self.sco_retry_at = Some(Instant::now() + SCO_RETRY);
            }
        }
        self.stop().await;
    }

    /// The headset's AVDTP delay report, which may change while it plays.
    /// Floss has no signal for it; polled once a second.
    async fn poll_delay_report(&self, addr: &str) {
        let (Some(media), Some(rings)) = (&self.media, self.rings.get(addr)) else { return };
        let Ok(pos) = media.get_presentation_position().await else { return };
        let ns = pos.get("remote_delay_report_ns").and_then(|v| u64::try_from(v).ok()).unwrap_or(0);
        if rings.flow.remote_ns.swap(ns, Ordering::Relaxed) != ns {
            log::info!("{addr}: the headset reports {} ms delay", ns / 1_000_000);
        }
    }

    async fn stop(&mut self) {
        let Some(a) = self.active.take() else { return };
        if let Some(media) = &self.media {
            if let Ok((_mine, theirs)) = UnixStream::pair() {
                let theirs: OwnedFd = theirs.into();
                let r = match &a {
                    Active::A2dp { .. } => media.stop_audio_request(Fd::from(&theirs)).await,
                    Active::Sco { addr, .. } => media.stop_sco_call(addr, Fd::from(&theirs)).await,
                };
                if let Err(e) = r {
                    log::warn!("{}: stopping audio: {e}", a.addr());
                }
            }
        }
        let addr = a.addr().to_string();
        let what = if matches!(a, Active::Sco { .. }) { "call ended" } else { "idle" };
        join(a).await;
        log::info!("{addr}: {what}");
    }
}

async fn join(a: Active) {
    tokio::task::spawn_blocking(move || match a {
        Active::A2dp { pump, .. } => pump.stop(),
        Active::Sco { sco, .. } => sco.stop(),
    })
    .await
    .ok();
}

fn status_stream(s: UnixStream) -> Res<tokio::net::UnixStream> {
    s.set_nonblocking(true)?;
    Ok(tokio::net::UnixStream::from_std(s)?)
}

/// The one status byte Floss writes on a listener.
async fn read_status(s: &mut tokio::net::UnixStream, timeout: Duration) -> Option<u8> {
    let mut byte = [0u8; 1];
    match tokio::time::timeout(timeout, s.read(&mut byte)).await {
        Ok(Ok(1)) => Some(byte[0]),
        _ => None,
    }
}

fn clone(d: &Dict) -> Dict {
    d.iter().filter_map(|(k, v)| Some((k.clone(), v.try_clone().ok()?))).collect()
}

/// The data socket appears with StartAudioRequest; Floss creates it on its
/// own thread, so it may take a moment.
pub(crate) async fn connect_retry(path: &str) -> Res<UnixStream> {
    let mut last = None;
    for _ in 0..50 {
        match UnixStream::connect(path) {
            Ok(s) => return Ok(s),
            Err(e) => last = Some(e),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(format!("{path}: {}", last.map(|e| e.to_string()).unwrap_or_default()).into())
}
