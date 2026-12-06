//! A known, steady latency, so video players can keep picture and sound in
//! sync.
//!
//! Between the sink and the headset's speaker sit:
//!
//! 1. the ring buffer (PipeWire process callback -> pump),
//! 2. Floss' data socket (pump -> Floss, read on Floss' 20 ms tick),
//! 3. Floss itself (encoding, sending),
//! 4. the headset (decoding, its own buffer), which it may tell in an AVDTP
//!    delay report.
//!
//! The pump keeps 2. at SOCK_TARGET. 1. would drift whenever the graph's
//! clock (often a sound card's crystal) and Floss' (the system clock) run
//! apart, so a controller holds it at RING_TARGET by nudging the stream's
//! resampler (`pw_stream_set_rate`), as PipeWire's pulse-tunnel does. The sum
//! is the sink's `ProcessLatency`, which PipeWire adds to what applications
//! see as the sink's latency.

use crate::BYTES_PER_SEC;
use pipewire as pw;
use pw::spa;
use spa::pod::{Object, Property, PropertyFlags, Value};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// Mean fill of the ring the controller aims for. It takes PipeWire's
/// quantum in one piece (1024 frames at 48 kHz are 21 ms) while the pump
/// takes 10 ms at a time.
pub const RING_TARGET: Duration = Duration::from_millis(25);
/// Floss' socket: the pump tops it up to this, enough to ride out Floss'
/// 20-23 ms reads and our own scheduling.
pub const SOCK_TARGET: Duration = Duration::from_millis(50);
/// Floss: a tick from reading the socket to the radio.
pub const FLOSS: Duration = Duration::from_millis(20);
/// The headset, when it sends no delay report. Measured on a soundcore P40i
/// (AAC); FLOSS_DESKTOP_USER_HEADSET_DELAY_MS overrides.
pub const HEADSET_DEFAULT: Duration = Duration::from_millis(150);

pub fn bytes(d: Duration) -> usize {
    (d.as_secs_f64() * BYTES_PER_SEC as f64) as usize
}

pub fn duration(bytes: usize) -> Duration {
    Duration::from_secs_f64(bytes as f64 / BYTES_PER_SEC as f64)
}

/// What the pump, the Floss side and the sink's process callback share.
pub struct Flow {
    /// The ring's mean fill the controller aims for.
    pub ring_target: Duration,
    /// The pump runs and drains the ring: the controller may act.
    pub pumping: AtomicBool,
    /// Mean audio bytes waiting in Floss' socket, as the pump sees them.
    pub sock_bytes: AtomicU64,
    /// The headset's AVDTP delay report in ns; 0 if it sends none.
    pub remote_ns: AtomicU64,
}

impl Flow {
    pub fn new(ring_target: Duration) -> Flow {
        Flow { ring_target, pumping: AtomicBool::new(false), sock_bytes: AtomicU64::new(0), remote_ns: AtomicU64::new(0) }
    }

    /// The latency behind the sink, as far as known.
    pub fn total(&self, headset_default: Duration) -> Duration {
        let sock = match self.sock_bytes.load(Ordering::Relaxed) {
            0 => SOCK_TARGET,
            b => duration(b as usize),
        };
        let remote = match self.remote_ns.load(Ordering::Relaxed) {
            0 => headset_default,
            ns => Duration::from_nanos(ns),
        };
        self.ring_target + sock + FLOSS + remote
    }
}

/// RING_TARGET, or FLOSS_DESKTOP_USER_RING_TARGET_MS (for a large quantum).
pub fn ring_target() -> Duration {
    std::env::var("FLOSS_DESKTOP_USER_RING_TARGET_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(RING_TARGET)
}

pub fn headset_default() -> Duration {
    std::env::var("FLOSS_DESKTOP_USER_HEADSET_DELAY_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(HEADSET_DEFAULT)
}

/// Holds the ring's mean fill at a target by adjusting the resampler's rate.
/// A PI controller on the smoothed fill: the proportional part works off an
/// offset in about TAU, the integral part takes up the clock drift (some
/// ppm to a few hundred).
pub struct RateControl {
    target: f64,
    mean: Option<f64>,
    integral: f64,
}

/// Seconds to work off an offset.
const TAU: f64 = 4.0;
/// Smoothing of the fill: the ring jumps by a quantum every cycle.
const SMOOTH: f64 = 1.0;
/// At most this far from 1: 0.5 % is 9 cents, inaudible while it settles.
const MAX_CORR: f64 = 0.005;
const MAX_INTEGRAL: f64 = 0.002;

impl RateControl {
    pub fn new(target: Duration) -> RateControl {
        RateControl { target: target.as_secs_f64(), mean: None, integral: 0.0 }
    }

    pub fn reset(&mut self) {
        self.mean = None;
        self.integral = 0.0;
    }

    /// The smoothed fill in seconds, once there is one.
    pub fn mean(&self) -> Option<f64> {
        self.mean
    }

    /// A new fill sample (seconds of audio in the ring) `dt` seconds after
    /// the last; returns the rate for `pw_stream_set_rate`. Above 1 the
    /// stream takes in more of the graph's samples per output sample, so the
    /// ring fills faster.
    pub fn update(&mut self, fill: f64, dt: f64) -> f64 {
        let mean = match self.mean {
            None => fill,
            Some(m) => m + (fill - m) * (dt / SMOOTH).min(1.0),
        };
        self.mean = Some(mean);
        // Positive: the ring is too empty and must fill faster.
        let error = self.target - mean;
        self.integral = (self.integral + error * dt / (TAU * TAU)).clamp(-MAX_INTEGRAL, MAX_INTEGRAL);
        1.0 + (error / TAU + self.integral).clamp(-MAX_CORR, MAX_CORR)
    }
}

/// Sets a stream's resampler rate. False if the stream has no adaptive
/// resampler.
pub fn set_rate(stream: &pw::stream::Stream, rate: f64) -> bool {
    // SAFETY: the stream pointer is valid for the call.
    unsafe { pw::sys::pw_stream_set_rate(stream.as_raw_ptr(), rate) >= 0 }
}

/// Announces the latency behind a sink stream (SPA_PARAM_ProcessLatency).
pub fn set_process_latency(stream: &pw::stream::Stream, latency: Duration) {
    let obj = Object {
        type_: spa::sys::SPA_TYPE_OBJECT_ParamProcessLatency,
        id: spa::sys::SPA_PARAM_ProcessLatency,
        properties: vec![Property {
            key: spa::sys::SPA_PARAM_PROCESS_LATENCY_ns,
            flags: PropertyFlags::empty(),
            value: Value::Long(latency.as_nanos() as i64),
        }],
    };
    let Ok((cursor, _)) = spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj)) else {
        return;
    };
    let bytes = cursor.into_inner();
    let Some(pod) = spa::pod::Pod::from_bytes(&bytes) else { return };
    let mut params = [pod.as_raw_ptr() as *const spa::sys::spa_pod];
    // SAFETY: the pointers are valid for the call; PipeWire copies the pod.
    let r = unsafe { pw::sys::pw_stream_update_params(stream.as_raw_ptr(), params.as_mut_ptr(), 1) };
    if r < 0 {
        log::warn!("announcing the sink's latency: error {r}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ring filled at the graph's pace times the rate, drained at the
    /// headset's: whatever the drift, the fill settles at the target.
    fn settles(drift: f64, start: f64) -> (f64, f64) {
        let mut c = RateControl::new(RING_TARGET);
        let dt = 0.021;
        let mut fill = start;
        let mut rate = 1.0;
        for _ in 0..(120.0 / dt) as usize {
            // In: dt of graph time, converted at `rate`, on a clock `drift`
            // off. Out: dt of headset time.
            fill += dt * (1.0 + drift) * rate - dt;
            fill = fill.max(0.0);
            rate = c.update(fill, dt);
        }
        (c.mean().unwrap(), rate)
    }

    #[test]
    fn settles_at_the_target() {
        let target = RING_TARGET.as_secs_f64();
        for drift in [0.0, 200e-6, -200e-6, 1e-3, -1e-3] {
            for start in [0.0, 0.2] {
                let (mean, rate) = settles(drift, start);
                assert!((mean - target).abs() < 0.002, "drift {drift}, start {start}: mean {mean}");
                // It ends up making up for the drift.
                assert!(((1.0 + drift) * rate - 1.0).abs() < 1e-4, "drift {drift}: rate {rate}");
            }
        }
    }

    #[test]
    fn never_audibly_off() {
        let mut c = RateControl::new(RING_TARGET);
        for fill in [0.0, 0.2, 10.0] {
            let r = c.update(fill, 0.02);
            assert!((r - 1.0).abs() <= MAX_CORR + 1e-12);
        }
    }

    #[test]
    fn total_adds_up() {
        let f = Flow::new(RING_TARGET);
        assert_eq!(f.total(HEADSET_DEFAULT), RING_TARGET + SOCK_TARGET + FLOSS + HEADSET_DEFAULT);
        f.sock_bytes.store(bytes(Duration::from_millis(40)) as u64, Ordering::Relaxed);
        f.remote_ns.store(180_000_000, Ordering::Relaxed);
        let t = f.total(HEADSET_DEFAULT);
        let want = RING_TARGET + Duration::from_millis(40) + FLOSS + Duration::from_millis(180);
        assert!(t.abs_diff(want) < Duration::from_millis(1), "{t:?}");
    }
}
