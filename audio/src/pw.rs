//! The PipeWire half: per headset one `Audio/Sink` node, and with HFP one
//! `Audio/Source` node for its microphone.

use crate::{Cmd, MicRing, Ring, Up, BYTES_PER_SEC, CHANNELS, FRAME, MIC_RATE, RATE};
use pipewire as pw;
use pw::properties::PropertiesBox;
use pw::spa;
use pw::stream::{StreamFlags, StreamListener, StreamRc, StreamState};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::UnboundedSender;

/// Ring buffer between the PipeWire process callback and the pump: 200 ms.
/// It only fills up while Floss is still starting the stream, or when the
/// two clocks drift apart; then the newest samples are dropped.
const RING_BYTES: usize = BYTES_PER_SEC / 5 / FRAME * FRAME;

/// Microphone samples, S16LE mono.
const MIC_BYTES_PER_SEC: usize = MIC_RATE as usize * 2;
/// Mic ring: 200 ms. The SCO thread fills it at the headset's clock, the
/// node drains it at the graph's.
const MIC_RING_BYTES: usize = MIC_BYTES_PER_SEC / 5;
/// Jitter buffer: the node starts handing out samples once this much is
/// there, and drops the oldest when the ring holds more than twice that.
const MIC_PREFILL: usize = MIC_BYTES_PER_SEC * 40 / 1000;

struct Stream {
    _listener: StreamListener<()>,
    stream: StreamRc,
}

struct Node {
    sink: Stream,
    mic: Option<Stream>,
}

impl Node {
    fn disconnect(self) {
        let _ = self.sink.stream.disconnect();
        if let Some(m) = self.mic {
            let _ = m.stream.disconnect();
        }
    }
}

pub fn run(cmds: pw::channel::Receiver<Cmd>, up: UnboundedSender<Up>) -> Result<(), pw::Error> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;

    // PipeWire restarted or the connection broke: exit, systemd restarts us
    // and the sinks are created anew.
    let ml = mainloop.clone();
    let _core_listener = core
        .add_listener_local()
        .error(move |id, _seq, res, msg| {
            log::warn!("PipeWire error on object {id}: {msg} ({res})");
            if id == pw::core::PW_ID_CORE {
                ml.quit();
            }
        })
        .register();

    // Who records from a microphone: the links out of its node. The stream
    // state is no signal for that, since an unlinked node keeps running as
    // long as its driver does, for one while something still plays to the
    // headset.
    let registry = core.get_registry_rc()?;
    let mic_links: Rc<RefCell<MicLinks>> = Rc::default();
    let _registry_listener = registry
        .add_listener_local()
        .global({
            let (m, up) = (mic_links.clone(), up.clone());
            move |g| m.borrow_mut().global(g, &up)
        })
        .global_remove({
            let (m, up) = (mic_links.clone(), up.clone());
            move |id| m.borrow_mut().remove(id, &up)
        })
        .register();

    let nodes: Rc<RefCell<HashMap<String, Node>>> = Rc::default();
    let _rx = cmds.attach(mainloop.loop_(), {
        let nodes = nodes.clone();
        let core = core.clone();
        move |cmd| match cmd {
            Cmd::Add { addr, name, hfp } => {
                if nodes.borrow().contains_key(&addr) {
                    return;
                }
                let (sink, speaker) = match make_sink(&core, &addr, &name, up.clone()) {
                    Ok(s) => s,
                    Err(e) => return log::error!("sink for {addr}: {e}"),
                };
                log::info!("sink for {addr} ({name})");
                let (mic, mic_ring) = if hfp {
                    match make_mic(&core, &addr, &name) {
                        Ok((m, r)) => {
                            log::info!("microphone for {addr} ({name})");
                            (Some(m), Some(r))
                        }
                        Err(e) => {
                            log::error!("microphone for {addr}: {e}");
                            (None, None)
                        }
                    }
                } else {
                    (None, None)
                };
                let _ = up.send(Up::Nodes { addr: addr.clone(), speaker, mic: mic_ring });
                nodes.borrow_mut().insert(addr, Node { sink, mic });
            }
            Cmd::Remove(addr) => {
                if let Some(n) = nodes.borrow_mut().remove(&addr) {
                    log::info!("removing nodes for {addr}");
                    n.disconnect();
                }
            }
            Cmd::Clear => {
                for (addr, n) in nodes.borrow_mut().drain() {
                    log::info!("removing nodes for {addr}");
                    n.disconnect();
                }
            }
        }
    });

    mainloop.run();
    Ok(())
}

pub fn node_name(addr: &str) -> String {
    format!("floss_output.{}.a2dp-sink", addr.replace(':', "_"))
}

pub fn mic_node_name(addr: &str) -> String {
    format!("floss_input.{}.hfp-mic", addr.replace(':', "_"))
}

/// The address in a name made by [`mic_node_name`].
fn mic_node_addr(name: &str) -> Option<String> {
    let a = name.strip_prefix("floss_input.")?.strip_suffix(".hfp-mic")?;
    Some(a.replace('_', ":"))
}

/// Counts links out of our microphone nodes and reports MicOn on the first,
/// MicOff when the last is gone.
#[derive(Default)]
struct MicLinks {
    /// Node id -> headset address.
    nodes: HashMap<u32, String>,
    /// Link id -> headset address.
    links: HashMap<u32, String>,
    users: HashMap<String, usize>,
}

impl MicLinks {
    fn global(&mut self, g: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>, up: &UnboundedSender<Up>) {
        let Some(props) = g.props else { return };
        match g.type_ {
            pw::types::ObjectType::Node => {
                if let Some(addr) = props.get(*pw::keys::NODE_NAME).and_then(mic_node_addr) {
                    self.nodes.insert(g.id, addr);
                }
            }
            pw::types::ObjectType::Link => {
                let out = props.get(*pw::keys::LINK_OUTPUT_NODE).and_then(|n| n.parse::<u32>().ok());
                let Some(addr) = out.and_then(|n| self.nodes.get(&n)).cloned() else { return };
                let users = self.users.entry(addr.clone()).or_default();
                *users += 1;
                log::debug!("{addr} mic: link {} ({users} now)", g.id);
                if *users == 1 {
                    let _ = up.send(Up::MicOn { addr: addr.clone() });
                }
                self.links.insert(g.id, addr);
            }
            _ => {}
        }
    }

    fn remove(&mut self, id: u32, up: &UnboundedSender<Up>) {
        if let Some(addr) = self.links.remove(&id) {
            let users = self.users.entry(addr.clone()).or_default();
            *users = users.saturating_sub(1);
            log::debug!("{addr} mic: link {id} gone ({users} left)");
            if *users == 0 {
                let _ = up.send(Up::MicOff { addr });
            }
        } else if let Some(addr) = self.nodes.remove(&id) {
            self.users.remove(&addr);
        }
    }
}

/// An EnumFormat param for S16LE at `rate` with the given channel positions.
fn format_param(rate: u32, positions: &[u32]) -> Result<Vec<u8>, pw::Error> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::S16LE);
    info.set_rate(rate);
    info.set_channels(positions.len() as u32);
    let mut pos = [0u32; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
    pos[..positions.len()].copy_from_slice(positions);
    info.set_position(pos);
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    Ok(spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map_err(|_| pw::Error::CreationFailed)?
    .0
    .into_inner())
}

fn make_sink(
    core: &pw::core::CoreRc,
    addr: &str,
    name: &str,
    up: UnboundedSender<Up>,
) -> Result<(Stream, Ring), pw::Error> {
    let mut props = PropertiesBox::new();
    for (k, v) in [
        (*pw::keys::MEDIA_TYPE, "Audio"),
        (*pw::keys::MEDIA_CLASS, "Audio/Sink"),
        (*pw::keys::NODE_NAME, &node_name(addr)),
        (*pw::keys::NODE_DESCRIPTION, if name.is_empty() { addr } else { name }),
        ("node.nick", if name.is_empty() { addr } else { name }),
        ("device.icon_name", "audio-headphones-bluetooth"),
        ("device.bus", "bluetooth"),
        ("device.form_factor", "headphone"),
        ("api.floss.address", addr),
        ("api.floss.profile", "a2dp-sink"),
        // Higher than the default sink priority of built-in cards, like
        // bluez5 does: a headset that connects becomes the default.
        ("priority.session", "1010"),
        ("priority.driver", "1010"),
    ] {
        props.insert(k, v);
    }

    let (mut prod, cons) = ringbuf::HeapRb::<u8>::new(RING_BYTES).split();
    let ring: Ring = Arc::new(Mutex::new(cons));

    let stream = StreamRc::new(core.clone(), &node_name(addr), props)?;
    let a = addr.to_string();
    let listener = stream
        .add_local_listener_with_user_data(())
        .state_changed(move |_, _, old, new| {
            log::debug!("{a}: {old:?} -> {new:?}");
            match new {
                StreamState::Streaming => {
                    let _ = up.send(Up::Play { addr: a.clone() });
                }
                _ if old == StreamState::Streaming => {
                    let _ = up.send(Up::Idle { addr: a.clone() });
                }
                _ => {}
            }
        })
        .process(move |stream, _| {
            let Some(mut buf) = stream.dequeue_buffer() else { return };
            let Some(d) = buf.datas_mut().first_mut() else { return };
            let (off, size) = (d.chunk().offset() as usize, d.chunk().size() as usize);
            let Some(data) = d.data() else { return };
            let Some(pcm) = data.get(off..off + size) else { return };
            // Whole frames only, so the pump never splits one.
            let n = pcm.len().min(prod.vacant_len()) / FRAME * FRAME;
            prod.push_slice(&pcm[..n]);
        })
        .register()?;

    let bytes = format_param(RATE, &[spa::sys::SPA_AUDIO_CHANNEL_FL, spa::sys::SPA_AUDIO_CHANNEL_FR])?;
    let mut params = [spa::pod::Pod::from_bytes(&bytes).ok_or(pw::Error::CreationFailed)?];
    debug_assert_eq!(CHANNELS, 2);

    stream.connect(
        spa::utils::Direction::Input,
        None,
        StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;
    Ok((Stream { _listener: listener, stream }, ring))
}

/// The headset microphone. Recording from it is what starts a call.
fn make_mic(
    core: &pw::core::CoreRc,
    addr: &str,
    name: &str,
) -> Result<(Stream, MicRing), pw::Error> {
    let label = if name.is_empty() { addr } else { name };
    let mut props = PropertiesBox::new();
    for (k, v) in [
        (*pw::keys::MEDIA_TYPE, "Audio"),
        (*pw::keys::MEDIA_CLASS, "Audio/Source"),
        (*pw::keys::NODE_NAME, &mic_node_name(addr)),
        (*pw::keys::NODE_DESCRIPTION, label),
        ("node.nick", label),
        ("device.icon_name", "audio-headset-bluetooth"),
        ("device.bus", "bluetooth"),
        ("device.form_factor", "headset"),
        ("api.floss.address", addr),
        ("api.floss.profile", "hfp-mic"),
        // Below built-in microphones: using this one costs the headset its
        // music quality for as long as something records, so it is picked,
        // not taken by default.
        ("priority.session", "900"),
        ("priority.driver", "900"),
    ] {
        props.insert(k, v);
    }

    let (prod, mut cons) = ringbuf::HeapRb::<u8>::new(MIC_RING_BYTES).split();
    let ring: MicRing = Arc::new(Mutex::new(prod));

    let stream = StreamRc::new(core.clone(), &mic_node_name(addr), props)?;
    let a = addr.to_string();
    let mut primed = false;
    // Cycles that found the ring empty while samples were flowing.
    let underruns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let underruns_rt = underruns.clone();
    let listener = stream
        .add_local_listener_with_user_data(())
        .state_changed(move |_, _, old, new| {
            log::debug!("{a} mic: {old:?} -> {new:?}");
            match new {
                StreamState::Streaming => {
                    underruns.store(0, std::sync::atomic::Ordering::Relaxed);
                }
                _ if old == StreamState::Streaming => {
                    let u = underruns.load(std::sync::atomic::Ordering::Relaxed);
                    log::info!("{a}: microphone stopped, {u} underruns");
                }
                _ => {}
            }
        })
        .process(move |stream, _| {
            let Some(mut buf) = stream.dequeue_buffer() else { return };
            let requested = buf.requested() as usize;
            let Some(d) = buf.datas_mut().first_mut() else { return };
            let Some(data) = d.data() else { return };
            let mut n = data.len() / 2 * 2;
            if requested > 0 {
                n = n.min(requested * 2);
            }
            // Clocks drift: keep the ring near the prefill.
            let queued = cons.occupied_len();
            if queued > 2 * MIC_PREFILL {
                cons.skip(queued - MIC_PREFILL);
            }
            if !primed && cons.occupied_len() >= MIC_PREFILL {
                primed = true;
            }
            let got = if primed { cons.pop_slice(&mut data[..n]) / 2 * 2 } else { 0 };
            if got < n {
                // No call yet, or an underrun: silence, and fill up again.
                if primed {
                    underruns_rt.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                data[got..n].fill(0);
                primed = false;
            }
            let chunk = d.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = 2;
            *chunk.size_mut() = n as u32;
        })
        .register()?;

    let bytes = format_param(MIC_RATE, &[spa::sys::SPA_AUDIO_CHANNEL_MONO])?;
    let mut params = [spa::pod::Pod::from_bytes(&bytes).ok_or(pw::Error::CreationFailed)?];
    stream.connect(
        spa::utils::Direction::Output,
        None,
        StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;
    Ok((Stream { _listener: listener, stream }, ring))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mic_node_name_round_trips() {
        let a = "F0:F0:F0:F0:F0:02";
        assert_eq!(mic_node_addr(&mic_node_name(a)).as_deref(), Some(a));
        assert_eq!(mic_node_addr(&node_name(a)), None);
    }
}
