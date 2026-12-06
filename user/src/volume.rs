//! Hardware volume: the headset's own volume (AVRCP absolute volume 0..127,
//! HFP speaker gain 0..15) behind the sink node's volume.
//!
//! PipeWire node volumes are linear factors; like bluez5, the headset gets
//! their cube root scaled to its range, so the slider and the headset's
//! steps feel alike. With hardware volume on, the sink node keeps its
//! `channelVolumes` (what volume controls show) but its `softVolumes` (what
//! PipeWire applies to the samples) stay at 1, so the volume is applied
//! once, in the headset. PipeWire's RAOP sink does the same.

use pipewire as pw;
use pw::spa;
use spa::pod::{Object, Property, PropertyFlags, Value, ValueArray};

pub const AVRCP_MAX: u8 = 127;
pub const HFP_MAX: u8 = 15;
/// The most a headset gets when hardware volume starts: half on the cubic
/// slider. Floss does not pass on the headset's own volume at connect (it
/// expects the computer to set one), and a sink without a saved volume
/// starts at 100 %.
pub const START_MAX: f32 = 0.125;

/// A linear node volume as a headset volume step in 0..=max.
pub fn to_hw(linear: f32, max: u8) -> u8 {
    (linear.clamp(0.0, 1.0).cbrt() * max as f32).round() as u8
}

/// A headset volume step as a linear node volume.
pub fn from_hw(step: u8, max: u8) -> f32 {
    (step.min(max) as f32 / max as f32).powi(3)
}

/// `channelVolumes` from a Props param, if it has them.
pub fn channel_volumes(pod: &spa::pod::Pod) -> Option<Vec<f32>> {
    let (_, Value::Object(obj)) = spa::pod::deserialize::PodDeserializer::deserialize_any_from(pod.as_bytes()).ok()? else {
        return None;
    };
    obj.properties.into_iter().find_map(|p| match p.value {
        Value::ValueArray(ValueArray::Float(v)) if p.key == spa::sys::SPA_PROP_channelVolumes && !v.is_empty() => Some(v),
        _ => None,
    })
}

/// Sets a stream's `channelVolumes` and `softVolumes`.
pub fn set(stream: &pw::stream::Stream, channel: &[f32], soft: &[f32]) {
    let prop = |key, v: &[f32]| Property { key, flags: PropertyFlags::empty(), value: Value::ValueArray(ValueArray::Float(v.to_vec())) };
    let obj = Object {
        type_: spa::utils::SpaTypes::ObjectParamProps.as_raw(),
        id: spa::param::ParamType::Props.as_raw(),
        properties: vec![prop(spa::sys::SPA_PROP_channelVolumes, channel), prop(spa::sys::SPA_PROP_softVolumes, soft)],
    };
    let Ok((cursor, _)) = spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj)) else {
        return;
    };
    let bytes = cursor.into_inner();
    let Some(pod) = spa::pod::Pod::from_bytes(&bytes) else { return };
    // SAFETY: both pointers are valid for the call; PipeWire copies the pod.
    let r = unsafe { pw::sys::pw_stream_set_param(stream.as_raw_ptr(), spa::sys::SPA_PARAM_Props, pod.as_raw_ptr()) };
    if r < 0 {
        log::warn!("setting the sink volume: error {r}");
    }
}

/// Headsets known to take absolute volume, kept across restarts: Floss
/// tells only when AVRCP connects, not for a headset that was connected
/// before we started.
pub struct Remembered {
    path: Option<std::path::PathBuf>,
    addrs: std::collections::BTreeSet<String>,
}

impl Remembered {
    /// `$XDG_STATE_HOME/floss-desktop-user/absolute-volume`, else under
    /// `~/.local/state`.
    pub fn load() -> Remembered {
        let dir = std::env::var_os("XDG_STATE_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".local/state")));
        let Some(dir) = dir else { return Remembered::at(None) };
        let path = dir.join("floss-desktop-user/absolute-volume");
        // Until 6.12.2026 this daemon was floss-pipewire.
        let old = dir.join("floss-pipewire");
        if !path.exists() && old.join("absolute-volume").exists() {
            let _ = std::fs::rename(&old, dir.join("floss-desktop-user"));
        }
        Remembered::at(Some(path))
    }

    pub fn at(path: Option<std::path::PathBuf>) -> Remembered {
        let text = path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
        let addrs = text.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_uppercase).collect();
        Remembered { path, addrs }
    }

    pub fn contains(&self, addr: &str) -> bool {
        self.addrs.contains(&addr.to_uppercase())
    }

    pub fn set(&mut self, addr: &str, on: bool) {
        let addr = addr.to_uppercase();
        let changed = if on { self.addrs.insert(addr) } else { self.addrs.remove(&addr) };
        if !changed {
            return;
        }
        let Some(path) = &self.path else { return };
        let text: String = self.addrs.iter().map(|a| format!("{a}\n")).collect();
        let r = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::write(path, text));
        if let Err(e) = r {
            log::warn!("{}: {e}", path.display());
        }
    }
}

/// The mean of a node's channel volumes.
pub fn mean(v: &[f32]) -> f32 {
    if v.is_empty() { 1.0 } else { v.iter().sum::<f32>() / v.len() as f32 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ends_map_to_ends() {
        assert_eq!(to_hw(0.0, AVRCP_MAX), 0);
        assert_eq!(to_hw(1.0, AVRCP_MAX), 127);
        assert_eq!(to_hw(2.0, HFP_MAX), 15);
        assert_eq!(from_hw(127, AVRCP_MAX), 1.0);
        assert_eq!(from_hw(0, HFP_MAX), 0.0);
    }

    #[test]
    fn every_step_round_trips() {
        for s in 0..=AVRCP_MAX {
            assert_eq!(to_hw(from_hw(s, AVRCP_MAX), AVRCP_MAX), s);
        }
        for s in 0..=HFP_MAX {
            assert_eq!(to_hw(from_hw(s, HFP_MAX), HFP_MAX), s);
        }
    }

    #[test]
    fn cubic_like_bluez5() {
        // 50 % on a cubic slider is 0.125 linear; the headset gets its middle.
        assert_eq!(to_hw(0.125, AVRCP_MAX), 64);
    }

    #[test]
    fn remembers_across_loads() {
        let dir = std::env::temp_dir().join(format!("floss-desktop-user-test-{}", std::process::id()));
        let path = dir.join("sub/absolute-volume");
        let mut r = Remembered::at(Some(path.clone()));
        assert!(!r.contains("f0:f0:f0:aa:bb:0c"));
        r.set("f0:f0:f0:aa:bb:0c", true);
        r.set("F0:F0:F0:F0:F0:02", true);
        r.set("F0:F0:F0:F0:F0:02", false);
        let r = Remembered::at(Some(path));
        assert!(r.contains("F0:F0:F0:AA:BB:0C"));
        assert!(!r.contains("F0:F0:F0:F0:F0:02"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn props_round_trip() {
        let obj = Object {
            type_: spa::utils::SpaTypes::ObjectParamProps.as_raw(),
            id: spa::param::ParamType::Props.as_raw(),
            properties: vec![
                Property { key: spa::sys::SPA_PROP_mute, flags: PropertyFlags::empty(), value: Value::Bool(false) },
                Property {
                    key: spa::sys::SPA_PROP_channelVolumes,
                    flags: PropertyFlags::empty(),
                    value: Value::ValueArray(ValueArray::Float(vec![0.5, 0.25])),
                },
            ],
        };
        let bytes = spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj))
            .unwrap()
            .0
            .into_inner();
        let pod = spa::pod::Pod::from_bytes(&bytes).unwrap();
        assert_eq!(channel_volumes(pod), Some(vec![0.5, 0.25]));
    }
}
