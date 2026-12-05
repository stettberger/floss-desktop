//! The PipeWire half: one `Audio/Sink` node per headset.

use crate::{Cmd, Up, BYTES_PER_SEC, CHANNELS, FRAME, RATE};
use pipewire as pw;
use pw::properties::PropertiesBox;
use pw::spa;
use pw::stream::{StreamFlags, StreamListener, StreamRc, StreamState};
use ringbuf::traits::{Observer, Producer, Split};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::UnboundedSender;

/// Ring buffer between the PipeWire process callback and the pump: 200 ms.
/// It only fills up while Floss is still starting the stream, or when the
/// two clocks drift apart; then the newest samples are dropped.
const RING_BYTES: usize = BYTES_PER_SEC / 5 / FRAME * FRAME;

struct Node {
    _listener: StreamListener<()>,
    stream: StreamRc,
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

    let nodes: Rc<RefCell<HashMap<String, Node>>> = Rc::default();
    let _rx = cmds.attach(mainloop.loop_(), {
        let nodes = nodes.clone();
        let core = core.clone();
        move |cmd| match cmd {
            Cmd::Add { addr, name } => {
                if nodes.borrow().contains_key(&addr) {
                    return;
                }
                match make_sink(&core, &addr, &name, up.clone()) {
                    Ok(n) => {
                        log::info!("sink for {addr} ({name})");
                        nodes.borrow_mut().insert(addr, n);
                    }
                    Err(e) => log::error!("sink for {addr}: {e}"),
                }
            }
            Cmd::Remove(addr) => {
                if let Some(n) = nodes.borrow_mut().remove(&addr) {
                    log::info!("removing sink for {addr}");
                    let _ = n.stream.disconnect();
                }
            }
            Cmd::Clear => {
                for (addr, n) in nodes.borrow_mut().drain() {
                    log::info!("removing sink for {addr}");
                    let _ = n.stream.disconnect();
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

fn make_sink(
    core: &pw::core::CoreRc,
    addr: &str,
    name: &str,
    up: UnboundedSender<Up>,
) -> Result<Node, pw::Error> {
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
    let ring = Arc::new(Mutex::new(cons));

    let stream = StreamRc::new(core.clone(), &node_name(addr), props)?;
    let a = addr.to_string();
    let listener = stream
        .add_local_listener_with_user_data(())
        .state_changed(move |_, _, old, new| {
            log::debug!("{a}: {old:?} -> {new:?}");
            match new {
                StreamState::Streaming => {
                    let _ = up.send(Up::Play { addr: a.clone(), ring: ring.clone() });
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

    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::S16LE);
    info.set_rate(RATE);
    info.set_channels(CHANNELS);
    let mut pos = [0u32; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
    pos[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    pos[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(pos);
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    let bytes = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map_err(|_| pw::Error::CreationFailed)?
    .0
    .into_inner();
    let mut params = [spa::pod::Pod::from_bytes(&bytes).ok_or(pw::Error::CreationFailed)?];

    stream.connect(
        spa::utils::Direction::Input,
        None,
        StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;
    Ok(Node { _listener: listener, stream })
}
