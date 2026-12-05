//! floss-pipewire: PipeWire sinks for headsets connected through Floss.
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
//!   Floss' data socket, paced by the socket, and fills underruns with
//!   silence, because Floss does not.
//!
//! The two halves talk through channels: `Cmd` to the PipeWire loop, `Up`
//! back to the Floss side.

mod floss;
mod pump;
mod pw;

use std::sync::{Arc, Mutex};

/// S16LE, 44.1 kHz, 2 channels: Floss' A2DP source takes nothing else.
pub const RATE: u32 = 44_100;
pub const CHANNELS: u32 = 2;
pub const FRAME: usize = 4;
pub const BYTES_PER_SEC: usize = RATE as usize * FRAME;

pub type Ring = Arc<Mutex<ringbuf::HeapCons<u8>>>;

/// Floss side -> PipeWire loop.
#[derive(Debug)]
pub enum Cmd {
    /// A headset is ready for audio: create its sink.
    Add { addr: String, name: String },
    Remove(String),
    /// btadapterd went away: drop all sinks.
    Clear,
}

/// PipeWire loop -> Floss side.
pub enum Up {
    /// Something plays to the sink: start Floss' audio path and pump `ring`.
    Play { addr: String, ring: Ring },
    /// Playback stopped or the node went idle (WirePlumber suspends idle
    /// nodes after a few seconds): let the headset rest.
    Idle { addr: String },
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
