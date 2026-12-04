//! floss-a2dp-probe: checks Floss' A2DP data path without a sound server.
//!
//! Usage: floss-a2dp-probe [--hci N] [--seconds S] [AA:BB:CC:DD:EE:FF]
//!
//! 1. Media.Initialize() if needed, register a BluetoothMediaCallback.
//! 2. Pick the given device, or wait for OnBluetoothAudioDeviceAdded.
//! 3. SetActiveDevice, StartAudioRequest(listener fd), wait for the status
//!    byte (1 = started).
//! 4. Connect to /var/run/bluetooth/audio/.a2dp_data and write a 440 Hz
//!    sine as S16LE 44.1 kHz stereo, paced by write backpressure, reporting
//!    GetPresentationPosition every second.
//!
//! See docs/floss-audio.md for where these facts come from.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use zbus::zvariant::{Fd, ObjectPath, OwnedValue};
use zbus::{interface, proxy, Connection};

const DATA_SOCKET: &str = "/var/run/bluetooth/audio/.a2dp_data";
const RATE: u32 = 44_100;
const CHANNELS: usize = 2;

#[proxy(interface = "org.chromium.bluetooth.BluetoothMedia", default_service = "org.chromium.bluetooth")]
trait Media {
    fn register_callback(&self, cb: &ObjectPath<'_>) -> zbus::Result<bool>;
    fn initialize(&self) -> zbus::Result<bool>;
    fn is_initialized(&self) -> zbus::Result<bool>;
    fn set_active_device(&self, address: &str) -> zbus::Result<()>;
    fn start_audio_request(&self, listener: Fd<'_>) -> zbus::Result<bool>;
    fn stop_audio_request(&self, listener: Fd<'_>) -> zbus::Result<()>;
    fn get_a2dp_audio_started(&self, address: &str) -> zbus::Result<bool>;
    fn get_presentation_position(&self) -> zbus::Result<HashMap<String, OwnedValue>>;
}

struct MediaCallback {
    tx: mpsc::UnboundedSender<String>,
}

#[interface(name = "org.chromium.bluetooth.BluetoothMediaCallback")]
impl MediaCallback {
    fn on_bluetooth_audio_device_added(&self, device: HashMap<String, OwnedValue>) {
        println!("audio device added: {device:?}");
        if let Some(a) = device.get("address").and_then(|v| String::try_from(v.try_clone().ok()?).ok()) {
            let _ = self.tx.send(a);
        }
    }
    fn on_bluetooth_audio_device_removed(&self, addr: String) {
        println!("audio device removed: {addr}");
    }
    fn on_absolute_volume_supported_changed(&self, supported: bool) {
        println!("absolute volume supported: {supported}");
    }
    fn on_absolute_volume_changed(&self, volume: u8) {
        println!("absolute volume: {volume}");
    }
    fn on_hfp_volume_changed(&self, volume: u8, addr: String) {
        println!("hfp volume {addr}: {volume}");
    }
    fn on_hfp_audio_disconnected(&self, addr: String) {
        println!("hfp audio disconnected: {addr}");
    }
}

type Res<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[tokio::main]
async fn main() -> Res {
    let mut hci = 0;
    let mut seconds = 10u64;
    let mut addr = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--hci" => hci = args.next().ok_or("--hci N")?.parse()?,
            "--seconds" => seconds = args.next().ok_or("--seconds S")?.parse()?,
            "-h" | "--help" => {
                println!("usage: floss-a2dp-probe [--hci N] [--seconds S] [ADDRESS]");
                return Ok(());
            }
            _ => addr = Some(a.to_uppercase()),
        }
    }

    let conn = Connection::system().await?;
    let media = MediaProxy::builder(&conn).path(format!("/org/chromium/bluetooth/hci{hci}/media"))?.build().await?;

    let (tx, mut rx) = mpsc::unbounded_channel();
    let cb = "/floss_probe/media_cb";
    conn.object_server().at(cb, MediaCallback { tx }).await?;
    println!("RegisterCallback: {}", media.register_callback(&ObjectPath::try_from(cb)?).await?);
    if !media.is_initialized().await? {
        println!("Initialize: {}", media.initialize().await?);
    }

    let addr = match addr {
        Some(a) => a,
        None => {
            println!("waiting for a headset to connect (OnBluetoothAudioDeviceAdded) ...");
            rx.recv().await.ok_or("callback channel closed")?
        }
    };
    println!("using {addr}");
    media.set_active_device(&addr).await?;

    let (mine, theirs) = std::os::unix::net::UnixStream::pair()?;
    let theirs: OwnedFd = theirs.into();
    let accepted = media.start_audio_request(Fd::from(&theirs)).await?;
    println!("StartAudioRequest accepted: {accepted}");
    if !accepted {
        return Err("StartAudioRequest rejected (stream not ready, call active, or request pending)".into());
    }
    drop(theirs);
    mine.set_nonblocking(true)?;
    let mut status = UnixStream::from_std(mine)?;

    // The data socket exists from StartAudioRequest on; connect right away
    // so the stack sees the audio path open.
    let mut data = connect_retry(DATA_SOCKET).await?;
    println!("connected to {DATA_SOCKET}");

    let mut b = [0u8; 1];
    match tokio::time::timeout(Duration::from_secs(5), status.read(&mut b)).await {
        Ok(Ok(1)) => println!("stream status byte: {} ({})", b[0], if b[0] == 1 { "started" } else { "not started" }),
        Ok(r) => println!("status fd: {r:?}"),
        Err(_) => println!("no status byte within 5 s; continuing"),
    }

    let start = Instant::now();
    let mut phase = 0f64;
    let mut written = 0u64;
    let mut last_report = Instant::now();
    let frames_per_chunk = RATE as usize / 100; // 10 ms
    let mut buf = Vec::with_capacity(frames_per_chunk * CHANNELS * 2);
    while start.elapsed() < Duration::from_secs(seconds) {
        buf.clear();
        for _ in 0..frames_per_chunk {
            let s = ((phase.sin() * 0.2) * i16::MAX as f64) as i16;
            phase += 2.0 * std::f64::consts::PI * 440.0 / RATE as f64;
            for _ in 0..CHANNELS {
                buf.extend_from_slice(&s.to_le_bytes());
            }
        }
        // Blocking write paces us: the stack drains on its own timer and the
        // socket buffer is only ~14 KiB.
        data.write_all(&buf).await?;
        written += buf.len() as u64;
        if last_report.elapsed() >= Duration::from_secs(1) {
            last_report = Instant::now();
            let pos = media.get_presentation_position().await.ok();
            let started = media.get_a2dp_audio_started(&addr).await.unwrap_or(false);
            println!(
                "t={:>5.1}s written={written} B ({:.1} s of audio) started={started} position={pos:?}",
                start.elapsed().as_secs_f64(),
                written as f64 / (RATE as f64 * CHANNELS as f64 * 2.0)
            );
        }
    }

    let (mine, theirs) = std::os::unix::net::UnixStream::pair()?;
    let theirs: OwnedFd = theirs.into();
    media.stop_audio_request(Fd::from(&theirs)).await?;
    drop((mine, data));
    println!("stopped");
    Ok(())
}

async fn connect_retry(path: &str) -> Res<UnixStream> {
    for _ in 0..50 {
        match UnixStream::connect(path).await {
            Ok(s) => return Ok(s),
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    Err(format!("could not connect to {path}").into())
}
