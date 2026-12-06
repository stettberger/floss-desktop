//! The PipeWire half: per headset one `Audio/Sink` node, and with HFP one
//! `Audio/Source` node for its microphone; a playback stream while a phone
//! plays to us.

use crate::card;
use crate::latency::{self, Flow, RateControl};
use crate::volume;
use crate::{Cmd, MicRing, Ring, Up, BYTES_PER_SEC, CHANNELS, FRAME, MIC_RATE, RATE};
use pipewire as pw;
use pw::properties::PropertiesBox;
use pw::spa;
use pw::stream::{StreamFlags, StreamListener, StreamRc, StreamState};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::UnboundedSender;

/// Ring buffer between the PipeWire process callback and the pump: 200 ms.
/// While the pump runs, latency::RateControl holds it at RING_TARGET; it
/// fills up only while Floss is still starting the stream, and then the
/// newest samples are dropped.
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
    vol: Rc<SinkVolume>,
}

/// The sink's volume as far as hardware volume needs it.
#[derive(Default)]
struct SinkVolume {
    /// The headset applies the volume; PipeWire's soft volume stays at 1.
    hw: Cell<bool>,
    /// The last `channelVolumes`.
    channel: RefCell<Vec<f32>>,
}

impl SinkVolume {
    /// Hardware volume starts: the headset gets the sink's volume, at most
    /// START_MAX, and the sink shows what it got.
    fn start_hw(&self, stream: &pw::stream::Stream, addr: &str, up: &UnboundedSender<Up>) {
        let current = {
            let c = self.channel.borrow();
            if c.is_empty() { 1.0 } else { volume::mean(&c) }
        };
        let linear = current.min(volume::START_MAX);
        let channels = self.channel.borrow().len().max(CHANNELS as usize);
        *self.channel.borrow_mut() = vec![linear; channels];
        self.apply(stream);
        let _ = up.send(Up::Volume { addr: addr.to_string(), linear });
    }

    /// Applies the current mode to the stream.
    fn apply(&self, stream: &pw::stream::Stream) {
        let channel = self.channel.borrow();
        if channel.is_empty() {
            return;
        }
        let soft = if self.hw.get() { vec![1.0; channel.len()] } else { channel.clone() };
        volume::set(stream, &channel, &soft);
    }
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
            let (m, up, r) = (mic_links.clone(), up.clone(), registry.clone());
            move |g| MicLinks::global(&m, &r, g, &up)
        })
        .global_remove({
            let (m, up) = (mic_links.clone(), up.clone());
            move |id| m.borrow_mut().remove(id, &up)
        })
        .register();

    let nodes: Rc<RefCell<HashMap<String, Node>>> = Rc::default();
    // Per headset its device with the profiles (card.rs).
    let cards: Rc<RefCell<HashMap<String, card::Card>>> = Rc::default();
    let phone: Rc<RefCell<Option<Stream>>> = Rc::default();
    // A call through a phone: playback (the caller) and capture (us).
    let calls: Rc<RefCell<HashMap<String, (Stream, Stream)>>> = Rc::default();
    let _rx = cmds.attach(mainloop.loop_(), {
        let nodes = nodes.clone();
        let core = core.clone();
        move |cmd| match cmd {
            Cmd::Add { addr, name, hfp, hw_volume } => {
                if nodes.borrow().contains_key(&addr) || cards.borrow().contains_key(&addr) {
                    return;
                }
                // The device first; its nodes once it has a global id.
                let make = {
                    let (core, nodes, up, addr, name) = (core.clone(), nodes.clone(), up.clone(), addr.clone(), name.clone());
                    move |device: Option<u32>| add_nodes(&core, &nodes, &up, &addr, &name, hfp, hw_volume, device)
                };
                let select = {
                    let (up, addr) = (up.clone(), addr.clone());
                    move |profile, save| {
                        log::info!("{addr}: profile {} chosen{}", card::Profile::name(profile), if save { " (to keep)" } else { "" });
                        let _ = up.send(Up::Profile { addr: addr.clone(), profile, save });
                    }
                };
                let offer = card::Offer { aac: false, hfp };
                match card::Card::new(&core, &addr, &name, offer, card::Profile::A2dpSbc, Box::new(select), Box::new(make)) {
                    Ok(c) => {
                        cards.borrow_mut().insert(addr, c);
                    }
                    Err(e) => {
                        log::warn!("device for {addr}: {e}; nodes without it");
                        add_nodes(&core, &nodes, &up, &addr, &name, hfp, hw_volume, None);
                    }
                }
            }
            Cmd::Profile { addr, offer, active, save } => {
                if let Some(c) = cards.borrow().get(&addr) {
                    c.update(offer, active, save);
                }
            }
            Cmd::HwVolume { addr, on } => {
                if let Some(n) = nodes.borrow().get(&addr) {
                    if n.vol.hw.replace(on) != on {
                        log::info!("{addr}: volume {}", if on { "in the headset" } else { "in PipeWire" });
                        if on {
                            n.vol.start_hw(&n.sink.stream, &addr, &up);
                        } else {
                            n.vol.apply(&n.sink.stream);
                        }
                    }
                }
            }
            Cmd::Volume { addr, linear } => {
                if let Some(n) = nodes.borrow().get(&addr) {
                    let channels = n.vol.channel.borrow().len().max(CHANNELS as usize);
                    *n.vol.channel.borrow_mut() = vec![linear; channels];
                    if n.vol.hw.get() {
                        n.vol.apply(&n.sink.stream);
                    }
                }
            }
            Cmd::Remove(addr) => {
                cards.borrow_mut().remove(&addr);
                if let Some(n) = nodes.borrow_mut().remove(&addr) {
                    log::info!("removing nodes for {addr}");
                    n.disconnect();
                }
            }
            Cmd::Clear => {
                cards.borrow_mut().clear();
                for (addr, n) in nodes.borrow_mut().drain() {
                    log::info!("removing nodes for {addr}");
                    n.disconnect();
                }
            }
            Cmd::PhoneStart { addr, name, rate, channels, ring } => {
                if let Some(old) = phone.borrow_mut().take() {
                    let _ = old.stream.disconnect();
                }
                let kind = Playback::Music;
                match make_playback(&core, kind, &addr, &name, rate, channels, ring) {
                    Ok(s) => *phone.borrow_mut() = Some(s),
                    Err(e) => log::error!("phone stream for {addr}: {e}"),
                }
            }
            Cmd::PhoneStop => {
                if let Some(old) = phone.borrow_mut().take() {
                    let _ = old.stream.disconnect();
                }
            }
            Cmd::CallStart { addr, name, down, up } => {
                if let Some((a, b)) = calls.borrow_mut().remove(&addr) {
                    let _ = a.stream.disconnect();
                    let _ = b.stream.disconnect();
                }
                let made = make_playback(&core, Playback::Call, &addr, &name, MIC_RATE, 1, down)
                    .and_then(|p| Ok((p, make_capture(&core, &addr, &name, up)?)));
                match made {
                    Ok(pair) => {
                        calls.borrow_mut().insert(addr, pair);
                    }
                    Err(e) => log::error!("call streams for {addr}: {e}"),
                }
            }
            Cmd::CallStop { addr } => {
                if let Some((a, b)) = calls.borrow_mut().remove(&addr) {
                    let _ = a.stream.disconnect();
                    let _ = b.stream.disconnect();
                    log::info!("call streams for {addr} gone");
                }
            }
        }
    });

    mainloop.run();
    Ok(())
}

/// A headset's sink, and with HFP its microphone, below `device`.
#[allow(clippy::too_many_arguments)]
fn add_nodes(
    core: &pw::core::CoreRc,
    nodes: &Rc<RefCell<HashMap<String, Node>>>,
    up: &UnboundedSender<Up>,
    addr: &str,
    name: &str,
    hfp: bool,
    hw_volume: bool,
    device: Option<u32>,
) {
    if nodes.borrow().contains_key(addr) {
        return;
    }
    let vol = Rc::new(SinkVolume::default());
    vol.hw.set(hw_volume);
    let (sink, speaker, flow) = match make_sink(core, addr, name, device, up.clone(), vol.clone()) {
        Ok(s) => s,
        Err(e) => return log::error!("sink for {addr}: {e}"),
    };
    log::info!("sink for {addr} ({name}){}", if hw_volume { ", volume in the headset" } else { "" });
    let (mic, mic_ring) = if hfp {
        match make_mic(core, addr, name, device) {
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
    let _ = up.send(Up::Nodes { addr: addr.to_string(), speaker, mic: mic_ring, flow });
    if hw_volume {
        vol.start_hw(&sink.stream, addr, up);
    }
    nodes.borrow_mut().insert(addr.to_string(), Node { sink, mic, vol });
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
/// MicOff when the last is gone. Level meters (pavucontrol, desktop
/// settings) record from every source and must not start a call: links
/// marked passive do not count, nor links into capture streams that are
/// monitors (`stream.monitor`, pavucontrol's "Peak detect") or passive.
/// Both are only in the objects' info, so links out of our microphones and
/// all capture streams are bound.
#[derive(Default)]
struct MicLinks {
    /// Node id -> headset address.
    nodes: HashMap<u32, String>,
    links: HashMap<u32, MicLink>,
    /// Capture streams, which may record from our microphones.
    streams: HashMap<u32, CaptureStream>,
    users: HashMap<String, usize>,
}

struct MicLink {
    addr: String,
    /// The node that records.
    input: u32,
    /// From the link's info, once it came.
    passive: Option<bool>,
    /// Counted as a user.
    counted: bool,
    _proxy: pw::link::Link,
    _listener: Option<pw::link::LinkListener>,
}

struct CaptureStream {
    /// A level meter: `stream.monitor` or `node.passive`. None until its
    /// info came.
    meter: Option<bool>,
    _proxy: pw::node::Node,
    _listener: pw::node::NodeListener,
}

impl MicLinks {
    fn global(
        this: &Rc<RefCell<MicLinks>>,
        registry: &pw::registry::RegistryRc,
        g: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>,
        up: &UnboundedSender<Up>,
    ) {
        let Some(props) = g.props else { return };
        match g.type_ {
            pw::types::ObjectType::Node => {
                if let Some(addr) = props.get(*pw::keys::NODE_NAME).and_then(mic_node_addr) {
                    this.borrow_mut().nodes.insert(g.id, addr);
                } else if props.get(*pw::keys::MEDIA_CLASS).is_some_and(|c| c.starts_with("Stream/Input")) {
                    let proxy: pw::node::Node = match registry.bind(g) {
                        Ok(p) => p,
                        Err(e) => return log::debug!("binding capture stream {}: {e}", g.id),
                    };
                    let id = g.id;
                    let listener = proxy
                        .add_listener_local()
                        .info({
                            let (this, up) = (Rc::downgrade(this), up.clone());
                            move |info| {
                                if !info.change_mask().contains(pw::node::NodeChangeMask::PROPS) {
                                    return;
                                }
                                let Some(props) = info.props() else { return };
                                let meter = props.get("stream.monitor") == Some("true") || props.get("node.passive") == Some("true");
                                if let Some(this) = this.upgrade() {
                                    this.borrow_mut().stream_info(id, meter, &up);
                                }
                            }
                        })
                        .register();
                    this.borrow_mut().streams.insert(id, CaptureStream { meter: None, _proxy: proxy, _listener: listener });
                }
            }
            pw::types::ObjectType::Link => {
                let out = props.get(*pw::keys::LINK_OUTPUT_NODE).and_then(|n| n.parse::<u32>().ok());
                let Some(addr) = out.and_then(|n| this.borrow().nodes.get(&n).cloned()) else { return };
                let input = props.get(*pw::keys::LINK_INPUT_NODE).and_then(|n| n.parse::<u32>().ok()).unwrap_or(0);
                let proxy: pw::link::Link = match registry.bind(g) {
                    Ok(p) => p,
                    Err(e) => return log::warn!("{addr} mic: binding link {}: {e}", g.id),
                };
                let id = g.id;
                let listener = proxy
                    .add_listener_local()
                    .info({
                        let (this, up) = (Rc::downgrade(this), up.clone());
                        move |info| {
                            // Later infos (state changes) come without props.
                            if !info.change_mask().contains(pw::link::LinkChangeMask::PROPS) {
                                return;
                            }
                            let Some(props) = info.props() else { return };
                            let passive = props.get("link.passive") == Some("true");
                            if let Some(this) = this.upgrade() {
                                this.borrow_mut().link_info(id, passive, &up);
                            }
                        }
                    })
                    .register();
                this.borrow_mut()
                    .links
                    .insert(id, MicLink { addr, input, passive: None, counted: false, _proxy: proxy, _listener: Some(listener) });
            }
            _ => {}
        }
    }

    fn link_info(&mut self, id: u32, passive: bool, up: &UnboundedSender<Up>) {
        let Some(link) = self.links.get_mut(&id) else { return };
        link.passive = Some(passive);
        self.decide(id, up);
    }

    fn stream_info(&mut self, node: u32, meter: bool, up: &UnboundedSender<Up>) {
        let Some(s) = self.streams.get_mut(&node) else { return };
        s.meter = Some(meter);
        let waiting: Vec<u32> = self.links.iter().filter(|(_, l)| l.input == node).map(|(id, _)| *id).collect();
        for id in waiting {
            self.decide(id, up);
        }
    }

    /// Counts a link once its info and, if it goes into a capture stream,
    /// the stream's info are known.
    fn decide(&mut self, id: u32, up: &UnboundedSender<Up>) {
        let Some(link) = self.links.get(&id) else { return };
        if link.counted {
            return;
        }
        let Some(passive) = link.passive else { return };
        if passive {
            return log::debug!("{} mic: link {id} is passive (a level meter?)", link.addr);
        }
        match self.streams.get(&link.input).map(|s| s.meter) {
            Some(None) => return,
            Some(Some(true)) => return log::debug!("{} mic: link {id} goes to a level meter", link.addr),
            _ => {}
        }
        let Some(link) = self.links.get_mut(&id) else { return };
        link.counted = true;
        let users = self.users.entry(link.addr.clone()).or_default();
        *users += 1;
        log::debug!("{} mic: link {id} ({users} now)", link.addr);
        if *users == 1 {
            let _ = up.send(Up::MicOn { addr: link.addr.clone() });
        }
    }

    fn remove(&mut self, id: u32, up: &UnboundedSender<Up>) {
        if let Some(link) = self.links.remove(&id) {
            if !link.counted {
                return;
            }
            let users = self.users.entry(link.addr.clone()).or_default();
            *users = users.saturating_sub(1);
            log::debug!("{} mic: link {id} gone ({users} left)", link.addr);
            if *users == 0 {
                let _ = up.send(Up::MicOff { addr: link.addr });
            }
        } else if let Some(addr) = self.nodes.remove(&id) {
            self.users.remove(&addr);
        } else {
            self.streams.remove(&id);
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
    device: Option<u32>,
    up: UnboundedSender<Up>,
    vol: Rc<SinkVolume>,
) -> Result<(Stream, Ring, Arc<Flow>), pw::Error> {
    let mut props = PropertiesBox::new();
    if let Some(d) = device {
        props.insert("device.id", d.to_string());
    }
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
    let flow = Arc::new(Flow::new(latency::ring_target()));
    let headset_default = latency::headset_default();
    let mut latency_shown = flow.total(headset_default);
    let mut rate = RateControl::new(flow.ring_target);
    let mut last_report = std::time::Instant::now();
    let mut rate_on = false;
    let mut last_cycle: Option<std::time::Instant> = None;
    let mut last_check = std::time::Instant::now();
    let f = flow.clone();
    let a3 = addr.to_string();

    let stream = StreamRc::new(core.clone(), &node_name(addr), props)?;
    let a = addr.to_string();
    let a2 = addr.to_string();
    let up2 = up.clone();
    let listener = stream
        .add_local_listener_with_user_data(())
        // A volume control set the sink's volume. Our own set_param does not
        // come back here.
        .param_changed(move |stream, _, id, param| {
            if id != spa::sys::SPA_PARAM_Props {
                return;
            }
            let Some(channel) = param.and_then(volume::channel_volumes) else { return };
            *vol.channel.borrow_mut() = channel.clone();
            if vol.hw.get() {
                vol.apply(stream);
                let _ = up2.send(Up::Volume { addr: a2.clone(), linear: volume::mean(&channel) });
            }
        })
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
            drop(buf);

            // Hold the ring's fill while the pump drains it.
            let now = std::time::Instant::now();
            let dt = last_cycle.map_or(0.0, |t| now.duration_since(t).as_secs_f64());
            last_cycle = Some(now);
            if f.pumping.load(std::sync::atomic::Ordering::Relaxed) {
                // Mean over the cycle: the quantum arrives at once.
                let fill = latency::duration(prod.occupied_len().saturating_sub(n / 2)).as_secs_f64();
                let r = rate.update(fill, dt);
                if latency::set_rate(stream, r) {
                    rate_on = true;
                }
                if now.duration_since(last_report) >= std::time::Duration::from_secs(5) {
                    last_report = now;
                    log::debug!(
                        "{a3}: ring {:.1} ms (target {} ms), socket {:.1} ms, rate {:.5}",
                        rate.mean().unwrap_or(0.0) * 1e3,
                        f.ring_target.as_millis(),
                        latency::duration(f.sock_bytes.load(std::sync::atomic::Ordering::Relaxed) as usize).as_secs_f64() * 1e3,
                        r
                    );
                }
            } else if rate_on || rate.mean().is_some() {
                rate.reset();
                latency::set_rate(stream, 1.0);
                rate_on = false;
            }

            // Tell PipeWire when the latency behind the sink moved.
            if now.duration_since(last_check) >= std::time::Duration::from_secs(1) {
                last_check = now;
                let total = f.total(headset_default);
                if total.abs_diff(latency_shown) >= std::time::Duration::from_millis(4) {
                    log::debug!(
                        "{a3}: latency {} ms (ring {:.1} ms, socket {:.1} ms)",
                        total.as_millis(),
                        rate.mean().unwrap_or(0.0) * 1e3,
                        latency::duration(f.sock_bytes.load(std::sync::atomic::Ordering::Relaxed) as usize).as_secs_f64() * 1e3
                    );
                    latency_shown = total;
                    latency::set_process_latency(stream, total);
                }
            }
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
    latency::set_process_latency(&stream, flow.total(headset_default));
    Ok((Stream { _listener: listener, stream }, ring, flow))
}

/// What a phone sends us, as a playback stream like any app's: WirePlumber
/// links it to the default output and the mixer shows it with the phone's
/// name.
#[derive(Clone, Copy, PartialEq)]
enum Playback {
    /// Music (A2DP sink).
    Music,
    /// The caller's voice (HF client, SCO).
    Call,
}

impl Playback {
    /// The stream starts handing out samples once this much is there (in
    /// ms), and drops the oldest beyond twice that. The phone sends music
    /// in bursts of a few packets; SCO comes steadily every 7.5 ms.
    fn prefill_ms(self) -> usize {
        match self {
            Playback::Music => 80,
            Playback::Call => 40,
        }
    }
}

/// The echo-cancel pair the NixOS module sets up (services.floss.echoCancel).
/// Call streams ask for it; WirePlumber falls back to the default devices
/// when it is not there.
const ECHO_CANCEL_SINK: &str = "floss_echo_cancel_sink";
const ECHO_CANCEL_SOURCE: &str = "floss_echo_cancel_source";

fn make_playback(
    core: &pw::core::CoreRc,
    kind: Playback,
    addr: &str,
    name: &str,
    rate: u32,
    channels: u32,
    mut cons: ringbuf::HeapCons<u8>,
) -> Result<Stream, pw::Error> {
    let (prefix, role, media_name, profile) = match kind {
        Playback::Music => ("floss_phone", "Music", "Bluetooth audio", "a2dp-sink"),
        Playback::Call => ("floss_call", "Communication", "Call", "hfp-hf"),
    };
    let node_name = format!("{prefix}.{}", addr.replace(':', "_"));
    let mut props = PropertiesBox::new();
    for (k, v) in [
        (*pw::keys::MEDIA_TYPE, "Audio"),
        (*pw::keys::MEDIA_CATEGORY, "Playback"),
        (*pw::keys::MEDIA_ROLE, role),
        (*pw::keys::NODE_NAME, &node_name),
        (*pw::keys::NODE_DESCRIPTION, name),
        (*pw::keys::APP_NAME, name),
        ("application.icon_name", "phone"),
        ("media.name", media_name),
        ("api.floss.address", addr),
        ("api.floss.profile", profile),
        (*pw::keys::NODE_AUTOCONNECT, "true"),
    ] {
        props.insert(k, v);
    }
    if kind == Playback::Call {
        props.insert("target.object", ECHO_CANCEL_SINK);
    }
    let frame = 2 * channels as usize;
    let prefill = rate as usize * frame * kind.prefill_ms() / 1000 / frame * frame;
    let stream = StreamRc::new(core.clone(), "floss-phone", props)?;
    let mut primed = false;
    let a = addr.to_string();
    let listener = stream
        .add_local_listener_with_user_data(())
        .state_changed(move |_, _, old, new| log::debug!("{a} phone stream: {old:?} -> {new:?}"))
        .process(move |stream, _| {
            let Some(mut buf) = stream.dequeue_buffer() else { return };
            let requested = buf.requested() as usize;
            let Some(d) = buf.datas_mut().first_mut() else { return };
            let Some(data) = d.data() else { return };
            let mut n = data.len() / frame * frame;
            if requested > 0 {
                n = n.min(requested * frame);
            }
            // Clocks drift: keep the ring near the prefill.
            let queued = cons.occupied_len();
            if queued > 2 * prefill {
                cons.skip((queued - prefill) / frame * frame);
            }
            if !primed && cons.occupied_len() >= prefill {
                primed = true;
            }
            let got = if primed { cons.pop_slice(&mut data[..n]) / frame * frame } else { 0 };
            if got < n {
                data[got..n].fill(0);
                primed = false;
            }
            let chunk = d.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = frame as i32;
            *chunk.size_mut() = n as u32;
        })
        .register()?;
    let positions: &[u32] = if channels == 1 {
        &[spa::sys::SPA_AUDIO_CHANNEL_MONO]
    } else {
        &[spa::sys::SPA_AUDIO_CHANNEL_FL, spa::sys::SPA_AUDIO_CHANNEL_FR]
    };
    let bytes = format_param(rate, positions)?;
    let mut params = [spa::pod::Pod::from_bytes(&bytes).ok_or(pw::Error::CreationFailed)?];
    stream.connect(
        spa::utils::Direction::Output,
        None,
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;
    log::info!("{node_name} ({name}) in PipeWire");
    Ok(Stream { _listener: listener, stream })
}

/// Our side of a call through a phone: the default microphone, like a
/// softphone's capture stream. PipeWire converts to S16LE RATE stereo,
/// which the SCO thread takes.
fn make_capture(
    core: &pw::core::CoreRc,
    addr: &str,
    name: &str,
    mut prod: ringbuf::HeapProd<u8>,
) -> Result<Stream, pw::Error> {
    let node_name = format!("floss_call_mic.{}", addr.replace(':', "_"));
    let mut props = PropertiesBox::new();
    for (k, v) in [
        (*pw::keys::MEDIA_TYPE, "Audio"),
        (*pw::keys::MEDIA_CATEGORY, "Capture"),
        (*pw::keys::MEDIA_ROLE, "Communication"),
        (*pw::keys::NODE_NAME, &node_name),
        (*pw::keys::NODE_DESCRIPTION, name),
        (*pw::keys::APP_NAME, name),
        ("application.icon_name", "phone"),
        ("media.name", "Call"),
        ("api.floss.address", addr),
        ("api.floss.profile", "hfp-hf"),
        (*pw::keys::NODE_AUTOCONNECT, "true"),
    ] {
        props.insert(k, v);
    }
    props.insert("target.object", ECHO_CANCEL_SOURCE);
    let stream = StreamRc::new(core.clone(), "floss-call-mic", props)?;
    let a = addr.to_string();
    let listener = stream
        .add_local_listener_with_user_data(())
        .state_changed(move |_, _, old, new| log::debug!("{a} call mic: {old:?} -> {new:?}"))
        .process(move |stream, _| {
            let Some(mut buf) = stream.dequeue_buffer() else { return };
            let Some(d) = buf.datas_mut().first_mut() else { return };
            let size = d.chunk().size() as usize;
            let offset = d.chunk().offset() as usize;
            let Some(data) = d.data() else { return };
            let end = (offset + size).min(data.len());
            let bytes = &data[offset.min(end)..end];
            // A full ring means the phone is not taking it: drop the newest.
            let whole = bytes.len() / FRAME * FRAME;
            if prod.vacant_len() >= whole {
                prod.push_slice(&bytes[..whole]);
            }
        })
        .register()?;
    let bytes = format_param(RATE, &[spa::sys::SPA_AUDIO_CHANNEL_FL, spa::sys::SPA_AUDIO_CHANNEL_FR])?;
    let mut params = [spa::pod::Pod::from_bytes(&bytes).ok_or(pw::Error::CreationFailed)?];
    stream.connect(
        spa::utils::Direction::Input,
        None,
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;
    log::info!("{node_name} ({name}) in PipeWire");
    Ok(Stream { _listener: listener, stream })
}

/// The headset microphone. Recording from it is what starts a call.
fn make_mic(
    core: &pw::core::CoreRc,
    addr: &str,
    name: &str,
    device: Option<u32>,
) -> Result<(Stream, MicRing), pw::Error> {
    let label = if name.is_empty() { addr } else { name };
    let mut props = PropertiesBox::new();
    if let Some(d) = device {
        props.insert("device.id", d.to_string());
    }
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
