//! The call path: Floss' SCO data socket, both directions.
//!
//! Floss passes decoded voice from the headset as S16LE mono at the codec's
//! rate (CVSD 8 kHz, mSBC 16 kHz, LC3-SWB 32 kHz) and, right after every
//! piece it wrote, reads the same amount back to send to the headset
//! (docs/floss-audio.md, 2.2). The headset's clock drives it all, so this
//! thread just answers every read with a write of equal size:
//!
//! - headset -> microphone node: resampled to MIC_RATE.
//! - sink -> headset: whatever plays to the headset's (A2DP) sink, downmixed
//!   and resampled to the codec rate, else silence. Floss refuses A2DP
//!   during a call, so this keeps a video call's sound in the headset.

use crate::resample::{f32_to_s16, s16_to_f32, stereo_s16_to_mono_f32, Resampler};
use crate::{MicRing, Ring, FRAME, MIC_RATE, RATE};
use ringbuf::traits::{Consumer, Producer};
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct Sco {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Sco {
    /// `rate`: the codec's sample rate. `mic`: the microphone node's ring.
    /// `speaker`: what plays to the headset's sink (S16LE 44.1 kHz stereo).
    pub fn start(addr: String, sock: UnixStream, rate: u32, mic: MicRing, speaker: Ring) -> std::io::Result<Sco> {
        // The timeouts bound how long a stop can take.
        sock.set_read_timeout(Some(Duration::from_millis(200)))?;
        sock.set_write_timeout(Some(Duration::from_millis(200)))?;
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let thread = std::thread::Builder::new()
            .name(format!("sco {addr}"))
            .spawn(move || run(&addr, sock, rate, mic, speaker, &s))?;
        Ok(Sco { stop, thread: Some(thread) })
    }

    /// False once the thread ended on its own (Floss closed the socket).
    pub fn alive(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Sco {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn run(addr: &str, mut sock: UnixStream, rate: u32, mic: MicRing, speaker: Ring, stop: &AtomicBool) {
    let mut mic = mic.lock().unwrap();
    let mut speaker = speaker.lock().unwrap();
    // Whatever the sink queued before the call is stale.
    speaker.clear();

    let mut up = Resampler::new(rate, MIC_RATE);
    let mut down = Resampler::new(RATE, rate);
    // Outgoing voice, S16LE mono at the codec rate, ready to send.
    let mut tx: VecDeque<u8> = VecDeque::new();
    let bytes_per_ms = rate as usize * 2 / 1000;
    let mut buf = vec![0u8; 4096];
    let mut pcm = vec![0u8; 4096 / 2 * FRAME];
    let (mut fl, mut out_f, mut out_b) = (Vec::new(), Vec::new(), Vec::new());
    let mut carry: Option<u8> = None;
    let (mut received, mut sent_silence, mut dropped_mic) = (0usize, 0usize, 0usize);
    let started = Instant::now();
    let mut last_report = Instant::now();

    // For debugging: FLOSS_DESKTOP_USER_SCO_DUMP=<file> keeps the raw voice from
    // the headset (S16LE mono at `rate`), as Floss delivered it.
    let mut dump = std::env::var_os("FLOSS_DESKTOP_USER_SCO_DUMP").and_then(|p| std::fs::File::create(p).ok());
    log::info!("{addr}: call audio running at {rate} Hz");
    while !stop.load(Ordering::Relaxed) {
        let n = match sock.read(&mut buf) {
            Ok(0) => {
                log::info!("{addr}: Floss closed the SCO socket");
                break;
            }
            Ok(n) => n,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => continue,
            Err(e) => {
                log::warn!("{addr}: SCO socket: {e}");
                break;
            }
        };
        received += n;
        if let Some(d) = dump.as_mut() {
            let _ = d.write_all(&buf[..n]);
        }

        // Headset -> microphone. Samples are two bytes; reads need not be.
        let mut bytes: Vec<u8> = Vec::with_capacity(n + 1);
        bytes.extend(carry.take());
        bytes.extend_from_slice(&buf[..n]);
        if bytes.len() % 2 == 1 {
            carry = bytes.pop();
        }
        fl.clear();
        s16_to_f32(&bytes, &mut fl);
        out_f.clear();
        up.process(&fl, &mut out_f);
        out_b.clear();
        f32_to_s16(&out_f, &mut out_b);
        let pushed = mic.push_slice(&out_b);
        dropped_mic += out_b.len() - pushed;

        // Sink -> headset: everything the sink has queued, converted.
        loop {
            let got = speaker.pop_slice(&mut pcm) / FRAME * FRAME;
            if got == 0 {
                break;
            }
            fl.clear();
            stereo_s16_to_mono_f32(&pcm[..got], &mut fl);
            out_f.clear();
            down.process(&fl, &mut out_f);
            out_b.clear();
            f32_to_s16(&out_f, &mut out_b);
            tx.extend(&out_b);
        }
        // The sink runs on the graph clock, this on the headset's: keep the
        // backlog under 120 ms by dropping the oldest.
        if tx.len() > 120 * bytes_per_ms {
            let excess = tx.len() - 60 * bytes_per_ms;
            tx.drain(..excess & !1);
        }

        // Answer with exactly as much as came in.
        let have = tx.len().min(n);
        let mut reply: Vec<u8> = tx.drain(..have).collect();
        if have < n {
            sent_silence += n - have;
            reply.resize(n, 0);
        }
        if let Err(e) = write_all(&mut sock, &reply, stop) {
            if e.kind() != ErrorKind::Interrupted {
                log::warn!("{addr}: SCO socket: {e}");
            }
            break;
        }

        if last_report.elapsed() >= Duration::from_secs(60) {
            last_report = Instant::now();
            log::info!(
                "{addr}: call {:.0} s, {:.0} s of voice from the headset",
                started.elapsed().as_secs_f64(),
                received as f64 / (rate as f64 * 2.0)
            );
        }
    }
    log::info!(
        "{addr}: call audio stopped after {:.1} s: {:.1} s voice in, {:.1} s silence sent, {} mic bytes dropped",
        started.elapsed().as_secs_f64(),
        received as f64 / (rate as f64 * 2.0),
        sent_silence as f64 / (rate as f64 * 2.0),
        dropped_mic
    );
}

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
