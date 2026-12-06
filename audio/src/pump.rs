//! Moves PCM from the ring buffer into Floss' A2DP data socket.
//!
//! Floss reads the socket on a 20 ms timer and sends what it finds; it does
//! not fill gaps (docs/floss-audio.md, 4.). The socket is the jitter buffer:
//! the pump tops it up to latency::SOCK_TARGET from the ring, which paces it
//! at Floss' rate, and tells `Flow` how much waits there. Only when the ring
//! is empty and the socket is nearly drained does it write silence, so the
//! headset hears a short gap instead of stuttering.
//!
//! The kernel counts a socket's queue in memory, not data: a 10 ms write of
//! 1764 bytes takes about 4 KiB. The pump measures that once on a socket
//! pair of its own and divides it out.

use crate::latency::{self, Flow};
use crate::{Ring, BYTES_PER_SEC, FRAME};
use ringbuf::traits::{Consumer, Observer};
use std::io::{ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// 10 ms of audio, the unit the pump writes.
const CHUNK: usize = BYTES_PER_SEC / 100 / FRAME * FRAME;
/// Floss read nothing for this long: it did not start the stream after all
/// (a start can get lost), so end and let the bridge start it again.
const STALL: Duration = Duration::from_secs(3);
/// Below this much audio in the socket an empty ring means an underrun is
/// coming.
const LOW_WATER: Duration = Duration::from_millis(25);

pub struct Pump {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Pump {
    pub fn start(addr: String, sock: UnixStream, ring: Ring, flow: Arc<Flow>) -> std::io::Result<Pump> {
        // The timeout bounds how long a stopped pump can hang in write().
        sock.set_write_timeout(Some(Duration::from_millis(200)))?;
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let thread = std::thread::Builder::new()
            .name(format!("pump {addr}"))
            .spawn(move || run(&addr, sock, ring, &flow, &s))?;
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

/// Kernel bytes one write of CHUNK takes in a Unix socket's queue.
fn chunk_cost() -> usize {
    let measure = || -> std::io::Result<usize> {
        let (mut a, _b) = UnixStream::pair()?;
        a.write_all(&[0u8; CHUNK])?;
        Ok(queued(&a).max(0) as usize)
    };
    match measure() {
        Ok(n) if n >= CHUNK => n,
        _ => CHUNK,
    }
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

fn run(addr: &str, mut sock: UnixStream, ring: Ring, flow: &Flow, stop: &AtomicBool) {
    let mut ring = ring.lock().unwrap();
    // The ring filled while Floss started the stream. Keep the newest, as
    // much as the controller aims for: the latency is right from the start.
    let keep = latency::bytes(flow.ring_target) / FRAME * FRAME;
    let stale = ring.occupied_len().saturating_sub(keep);
    ring.skip(stale);
    let cost = chunk_cost();
    // Audio bytes in the socket. Off by at most a chunk: the kernel frees a
    // write's memory only once Floss has read all of it.
    let backlog = |sock: &UnixStream| queued(sock).max(0) as usize * CHUNK / cost;
    let (target, low) = (latency::bytes(latency::SOCK_TARGET), latency::bytes(LOW_WATER));
    let mut mean = target as f64;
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

    flow.pumping.store(true, Ordering::Relaxed);
    let mut last_write = std::time::Instant::now();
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
        let queued = backlog(&sock);
        // Seen every 2 ms or so; a second or two of memory.
        mean += (queued as f64 - mean) / 500.0;
        flow.sock_bytes.store(mean.max(1.0) as u64, Ordering::Relaxed);
        if last_write.elapsed() >= STALL {
            log::warn!("{addr}: Floss has read nothing for {} s", STALL.as_secs());
            break;
        }
        let wrote = queued < target && (ring.occupied_len() >= CHUNK || queued < low);
        if wrote {
            last_write = std::time::Instant::now();
        }
        let r = if queued >= target {
            std::thread::sleep(Duration::from_millis(2));
            Ok(())
        } else if ring.occupied_len() >= CHUNK {
            let n = ring.pop_slice(&mut buf);
            played += n;
            write_all(&mut sock, &buf[..n], stop)
        } else if queued < low {
            // Whatever there is, and silence for the rest of the chunk.
            let n = ring.pop_slice(&mut buf) / FRAME * FRAME;
            buf[n..].fill(0);
            played += n;
            padded += CHUNK - n;
            write_all(&mut sock, if n > 0 { &buf } else { &silence }, stop)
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
    flow.pumping.store(false, Ordering::Relaxed);
    // What is left would play stale at the next start.
    ring.clear();
    log::info!(
        "{addr}: pump stopped after {:.1} s of audio, {:.2} s silence filled in",
        played as f64 / BYTES_PER_SEC as f64,
        padded as f64 / BYTES_PER_SEC as f64
    );
}
