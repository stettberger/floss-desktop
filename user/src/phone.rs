//! Music from a phone: the A2DP sink role.
//!
//! Floss' A2DP sink (our patch, nix/patches/floss-a2dp-sink.patch) decodes
//! what a phone plays and writes the PCM to a Unix socket, the stack being
//! the server. Each connection carries one stream: a 24-byte header (magic
//! "FSNK", rate, bits per sample, channels as u32 in host byte order, the
//! phone's address, 2 bytes padding), then interleaved PCM. The stack closes
//! the connection when the stream's format changes or it ends; it accepts
//! only while audio flows, so a connected client simply waits in `read`.
//!
//! Here the PCM goes into a ring that a PipeWire playback stream drains
//! (`pw::make_phone`); WirePlumber links it to the default output.

use crate::Cmd;
use ringbuf::traits::{Observer, Producer, Split};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::UnixStream;
use zbus::{proxy, Connection};

const SOCKET: &str = "/var/run/bluetooth/audio/.a2dp_sink_data";
const MAGIC: u32 = 0x4b4e_5346; // "FSNK"
/// The phone stopped sending (paused): end the PipeWire stream after this
/// long; it comes back with the next samples.
const IDLE: Duration = Duration::from_secs(2);
/// Ring between the socket and the PipeWire stream: 1 s.
const RING_SECONDS: usize = 1;

pub type PhoneRing = ringbuf::HeapCons<u8>;

#[derive(Debug, PartialEq)]
struct Header {
    rate: u32,
    bits: u32,
    channels: u32,
    addr: String,
}

fn parse_header(b: &[u8; 24]) -> Option<Header> {
    let word = |i: usize| u32::from_ne_bytes(b[i * 4..i * 4 + 4].try_into().unwrap());
    if word(0) != MAGIC {
        return None;
    }
    // RawAddress keeps the most significant byte first.
    let addr = b[16..22].iter().map(|x| format!("{x:02X}")).collect::<Vec<_>>().join(":");
    Some(Header { rate: word(1), bits: word(2), channels: word(3), addr })
}

#[proxy(interface = "org.bluez.Device1", default_service = "org.bluez")]
trait Device {
    #[zbus(property)]
    fn alias(&self) -> zbus::Result<String>;
}

/// The phone's name as the desktop shows it (the shim's Alias).
pub(crate) async fn name_of(addr: &str) -> Option<String> {
    let conn = Connection::system().await.ok()?;
    let path = format!("/org/bluez/hci0/dev_{}", addr.replace(':', "_"));
    DeviceProxy::builder(&conn).path(path).ok()?.build().await.ok()?.alias().await.ok()
}

pub async fn run(cmd: pipewire::channel::Sender<Cmd>) {
    loop {
        let mut sock = match UnixStream::connect(SOCKET).await {
            Ok(s) => s,
            Err(_) => {
                // No sink in this Floss build, or btadapterd restarting.
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        let mut hdr = [0u8; 24];
        if sock.read_exact(&mut hdr).await.is_err() {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        let Some(h) = parse_header(&hdr) else {
            log::warn!("phone audio: bad header");
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        };
        if h.bits != 16 || h.channels == 0 || h.channels > 2 {
            log::warn!("phone audio: {} bit, {} channels not supported", h.bits, h.channels);
            // Drain this stream so the stack does not stall on us.
            let mut sink = tokio::io::sink();
            let _ = tokio::io::copy(&mut sock, &mut sink).await;
            continue;
        }
        let name = name_of(&h.addr).await.unwrap_or_else(|| h.addr.clone());
        log::info!("phone audio from {} ({name}): {} Hz, {} channels", h.addr, h.rate, h.channels);
        stream(&mut sock, &h, &name, &cmd).await;
        log::info!("phone audio from {} ended", h.addr);
    }
}

/// Moves one stream from the socket into PipeWire until it ends.
async fn stream(sock: &mut UnixStream, h: &Header, name: &str, cmd: &pipewire::channel::Sender<Cmd>) {
    let frame = 2 * h.channels as usize;
    let mut buf = vec![0u8; 4096 / frame * frame];
    // Bytes at the front of `buf` that do not make a whole frame yet: socket
    // reads end anywhere, and dropping must never split a frame.
    let mut pending = 0;
    let mut open = false;
    let mut prod: Option<ringbuf::HeapProd<u8>> = None;
    loop {
        let n = match tokio::time::timeout(IDLE, sock.read(&mut buf[pending..])).await {
            Ok(Ok(0)) | Ok(Err(_)) => break,
            Ok(Ok(n)) => n,
            Err(_) => {
                // Paused on the phone.
                if open {
                    let _ = cmd.send(Cmd::PhoneStop);
                    open = false;
                    prod = None;
                }
                continue;
            }
        };
        if !open {
            let bytes = h.rate as usize * frame * RING_SECONDS;
            let (p, c) = ringbuf::HeapRb::<u8>::new(bytes / frame * frame).split();
            let start = Cmd::PhoneStart {
                addr: h.addr.clone(),
                name: name.to_string(),
                rate: h.rate,
                channels: h.channels,
                ring: c,
            };
            if cmd.send(start).is_err() {
                return;
            }
            prod = Some(p);
            open = true;
        }
        let total = pending + n;
        let whole = total / frame * frame;
        if let Some(p) = prod.as_mut() {
            // A full ring means PipeWire is not draining: drop the newest.
            if p.vacant_len() >= whole {
                p.push_slice(&buf[..whole]);
            }
        }
        buf.copy_within(whole..total, 0);
        pending = total - whole;
    }
    if open {
        let _ = cmd.send(Cmd::PhoneStop);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header() {
        let mut b = [0u8; 24];
        b[0..4].copy_from_slice(&MAGIC.to_ne_bytes());
        b[4..8].copy_from_slice(&44_100u32.to_ne_bytes());
        b[8..12].copy_from_slice(&16u32.to_ne_bytes());
        b[12..16].copy_from_slice(&2u32.to_ne_bytes());
        b[16..22].copy_from_slice(&[0x64, 0x9d, 0x38, 0xb8, 0x22, 0xc3]);
        assert_eq!(
            parse_header(&b),
            Some(Header { rate: 44_100, bits: 16, channels: 2, addr: "64:9D:38:B8:22:C3".into() })
        );
        b[0] = 0;
        assert_eq!(parse_header(&b), None);
    }
}
