//! floss-desktop-user: the user-session part of Floss on the desktop:
//! headsets as PipeWire devices, and file transfer with phones.
//!
//! Floss does A2DP itself and takes raw PCM over a Unix socket
//! (docs/floss-audio.md). This daemon runs in the user session next to
//! PipeWire and connects the two:
//!
//! - `floss`: system bus. Registers a BluetoothMediaCallback with btadapterd,
//!   follows headsets coming and going, and starts or stops Floss' audio path
//!   when PipeWire starts or stops playing to them.
//! - `pw`: the PipeWire main loop (main thread). One `Audio/Sink` node per
//!   headset, S16LE 44.1 kHz stereo (what Floss' SBC path takes; PipeWire
//!   converts everything else). Samples go into a ring buffer.
//! - `pump`: one thread while a headset plays. Moves the ring buffer into
//!   Floss' data socket, keeping a fixed amount there, and fills underruns
//!   with silence, because Floss does not.
//! - `latency`: holds the ring at a fixed fill (adaptive resampling) and
//!   tells PipeWire the latency behind the sink, for lip sync.
//! - `sco`: one thread during a call (HFP). Recording from the headset's
//!   microphone node starts it: mic samples go to the source node, and what
//!   plays to the headset's sink goes to the headset, downmixed and
//!   resampled to the voice codec, since Floss cannot run A2DP meanwhile.
//! - `volume`: the sink's volume as the headset's own (AVRCP absolute
//!   volume, HFP speaker gain), both ways, where the headset supports it.
//!
//! - `obex`: file transfer with phones (OBEX Object Push both ways), their
//!   contacts (PBAP) and messages (MAP) as obexd's `org.bluez.obex` on the
//!   session bus, over Floss' RFCOMM and L2CAP sockets. When a phone
//!   connects, its phonebook names the callers in `hf`'s notifications,
//!   and new messages show up as notifications.
//!
//! - `phone`: music from a phone (A2DP sink in Floss, our patch) as a
//!   PipeWire playback stream.
//!
//! - `mpris`: what the phone plays as an MPRIS player (AVRCP controller in
//!   Floss, our patch), for the desktop's media controls.
//!
//! - `hf`: calls through a phone (HF client in Floss, our patch): the
//!   caller as a playback stream, the default microphone to the phone, the
//!   phone's battery level, notifications for incoming calls.
//!
//! The two halves talk through channels: `Cmd` to the PipeWire loop, `Up`
//! back to the Floss side.

mod card;
mod floss;
mod hf;
mod latency;
mod mpris;
mod obex;
mod phone;
mod pump;
mod pw;
mod resample;
mod sco;
mod volume;

use std::sync::{Arc, Mutex};

/// S16LE, 44.1 kHz, 2 channels: Floss' A2DP source takes nothing else.
pub const RATE: u32 = 44_100;
pub const CHANNELS: u32 = 2;
pub const FRAME: usize = 4;
pub const BYTES_PER_SEC: usize = RATE as usize * FRAME;

pub type Ring = Arc<Mutex<ringbuf::HeapCons<u8>>>;

/// The microphone node: S16LE mono at 16 kHz (mSBC's rate; CVSD and LC3
/// are resampled to it).
pub const MIC_RATE: u32 = 16_000;
pub type MicRing = Arc<Mutex<ringbuf::HeapProd<u8>>>;

/// Floss side -> PipeWire loop.
pub enum Cmd {
    /// A headset is ready for audio: create its sink, and with HFP its
    /// microphone.
    /// `hw_volume`: the headset takes AVRCP absolute volume.
    Add { addr: String, name: String, hfp: bool, hw_volume: bool },
    Remove(String),
    /// What the headset's device offers and which profile is active (from
    /// the Floss side, which runs the audio path). `save`: the user chose
    /// it, so the session manager may store it.
    Profile { addr: String, offer: card::Offer, active: card::Profile, save: bool },
    /// Whether the sink's volume is the headset's (else PipeWire applies it).
    HwVolume { addr: String, on: bool },
    /// The headset changed its volume: show it on the sink (linear).
    Volume { addr: String, linear: f32 },
    /// btadapterd went away: drop all sinks.
    Clear,
    /// A phone plays to us (A2DP sink): a playback stream fed from `ring`
    /// (S16LE, interleaved).
    PhoneStart { addr: String, name: String, rate: u32, channels: u32, ring: phone::PhoneRing },
    /// The phone's stream paused or ended.
    PhoneStop,
    /// A phone routes a call to us: the caller plays from `down` (S16LE
    /// MIC_RATE mono), the default microphone records into `up` (S16LE
    /// RATE stereo).
    CallStart { addr: String, name: String, down: ringbuf::HeapCons<u8>, up: ringbuf::HeapProd<u8> },
    CallStop { addr: String },
}

/// PipeWire loop -> Floss side.
pub enum Up {
    /// The nodes for a headset exist; these are their sample buffers: what
    /// plays to the sink (S16LE 44.1 kHz stereo) and what the microphone
    /// node delivers (S16LE 16 kHz mono).
    /// `flow`: shared with the pump and the sink's process callback.
    Nodes { addr: String, speaker: Ring, mic: Option<MicRing>, flow: Arc<latency::Flow> },
    /// Something plays to the sink.
    Play { addr: String },
    /// Playback stopped or the node went idle (WirePlumber suspends idle
    /// nodes after a few seconds): let the headset rest.
    Idle { addr: String },
    /// Something records from the microphone: start a call (SCO).
    MicOn { addr: String },
    MicOff { addr: String },
    /// The sink's volume changed (linear, mean of the channels); only sent
    /// while the sink has hardware volume.
    Volume { addr: String, linear: f32 },
    /// A client chose a profile on the headset's device; `save`: a user
    /// chose it (pavucontrol), not the session manager's policy.
    Profile { addr: String, profile: card::Profile, save: bool },
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let (cmd_tx, cmd_rx) = ::pipewire::channel::channel::<Cmd>();
    let (up_tx, up_rx) = tokio::sync::mpsc::unbounded_channel::<Up>();

    std::thread::Builder::new()
        .name("floss".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("tokio runtime");
            // File transfer runs beside the audio bridge; if it cannot start
            // (obexd owns the name), audio goes on without it.
            let (link, link_rx) = obex::link();
            rt.spawn(async {
                if let Err(e) = obex::run(link_rx).await {
                    log::warn!("file transfer (OBEX) off: {e}");
                }
            });
            rt.spawn(phone::run(cmd_tx.clone()));
            rt.spawn(hf::run(cmd_tx.clone(), link));
            rt.spawn(mpris::run());
            if let Err(e) = rt.block_on(floss::run(cmd_tx, up_rx)) {
                log::error!("Floss side: {e}");
            }
            // Without the system bus there is nothing to do; let systemd
            // restart us.
            std::process::exit(1);
        })
        .expect("thread");

    if let Err(e) = pw::run(cmd_rx, up_tx) {
        log::error!("PipeWire: {e}");
    }
    std::process::exit(1);
}
