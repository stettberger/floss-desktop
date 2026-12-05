//! Moves PCM from the ring buffer into Floss' A2DP data socket.
//!
//! Floss reads the socket on a 20 ms timer and sends what it finds; it does
//! not fill gaps (docs/floss-audio.md, 4.). The socket buffer (~14 KiB,
//! ~80 ms) is the jitter buffer: the pump keeps it full with what PipeWire
//! delivered and blocks while it is full, which paces it at the headset's
//! rate. Only when the ring is empty and the socket is nearly drained does
//! it write silence, so the headset hears a short gap instead of stuttering.

use crate::{Ring, BYTES_PER_SEC, FRAME};
use ringbuf::traits::Consumer;
use std::io::{ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// 10 ms of audio, the unit the pump writes.
const CHUNK: usize = BYTES_PER_SEC / 100 / FRAME * FRAME;
/// Below this many queued bytes (kernel accounting, which counts buffer
/// overhead as well) an empty ring means an underrun is coming.
const LOW_WATER: i32 = 3 * CHUNK as i32;

pub struct Pump {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Pump {
    pub fn start(addr: String, sock: UnixStream, ring: Ring) -> std::io::Result<Pump> {
        // The timeout bounds how long a stopped pump can hang in write().
        sock.set_write_timeout(Some(Duration::from_millis(200)))?;
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let thread = std::thread::Builder::new()
            .name(format!("pump {addr}"))
            .spawn(move || run(&addr, sock, ring, &s))?;
        Ok(Pump { stop, thread: Some(thread) })
    }

    /// False once the thread ended on its own (Floss closed the socket).
    pub fn alive(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Signals the thread and waits for it.
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Pump {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Bytes the peer has not read yet (SIOCOUTQ).
fn queued(sock: &UnixStream) -> i32 {
    let mut n: libc::c_int = 0;
    // SAFETY: TIOCOUTQ (== SIOCOUTQ) writes one int.
    let r = unsafe { libc::ioctl(sock.as_raw_fd(), libc::TIOCOUTQ, &mut n) };
    if r < 0 { 0 } else { n }
}

/// write_all that gives up when told to stop.
fn write_all(sock: &mut UnixStream, mut buf: &[u8], stop: &AtomicBool) -> std::io::Result<()> {
    while !buf.is_empty() {
        if stop.load(Ordering::Relaxed) {
            return Err(ErrorKind::Interrupted.into());
        }
        match sock.write(buf) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(n) => buf = &buf[n..],
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn run(addr: &str, mut sock: UnixStream, ring: Ring, stop: &AtomicBool) {
    let mut ring = ring.lock().unwrap();
    // Whatever was left from the last time is stale.
    ring.clear();
    let silence = vec![0u8; CHUNK];
    let mut buf = vec![0u8; CHUNK];
    let (mut played, mut padded) = (0usize, 0usize);

    // Start with 30 ms of silence: the first PipeWire cycle may come later
    // than Floss' first read.
    for _ in 0..3 {
        if let Err(e) = write_all(&mut sock, &silence, stop) {
            log::warn!("{addr}: data socket: {e}");
            return;
        }
    }

    let mut last_report = std::time::Instant::now();
    let mut reported_padded = 0usize;
    while !stop.load(Ordering::Relaxed) {
        // A running total now and then: browsers keep their stream open, so
        // the sink may never go idle and the summary below never come.
        if last_report.elapsed() >= Duration::from_secs(60) {
            last_report = std::time::Instant::now();
            log::info!(
                "{addr}: {:.0} s of audio so far, {:.2} s silence filled in ({:.2} s in the last minute)",
                played as f64 / BYTES_PER_SEC as f64,
                padded as f64 / BYTES_PER_SEC as f64,
                (padded - reported_padded) as f64 / BYTES_PER_SEC as f64
            );
            reported_padded = padded;
        }
        let n = ring.pop_slice(&mut buf);
        let r = if n > 0 {
            played += n;
            write_all(&mut sock, &buf[..n], stop)
        } else if queued(&sock) < LOW_WATER {
            padded += CHUNK;
            write_all(&mut sock, &silence, stop)
        } else {
            std::thread::sleep(Duration::from_millis(2));
            Ok(())
        };
        if let Err(e) = r {
            if e.kind() != ErrorKind::Interrupted {
                log::warn!("{addr}: data socket: {e}");
            }
            break;
        }
    }
    log::info!(
        "{addr}: pump stopped after {:.1} s of audio, {:.2} s silence filled in",
        played as f64 / BYTES_PER_SEC as f64,
        padded as f64 / BYTES_PER_SEC as f64
    );
}
