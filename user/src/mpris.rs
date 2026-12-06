//! What the phone plays, as an MPRIS player: GNOME's and KDE's media
//! controls, `playerctl` and media keys show its track and control it.
//!
//! Floss' AVRCP controller for the A2DP sink (our patch,
//! nix/patches/floss-avrcp-ctrl.patch) serves the phone's play status and
//! track on a Unix socket and takes keys there (protocol in
//! floss_avrcp_ctrl.cc). Each connected phone gets its own session-bus
//! connection with the name `org.mpris.MediaPlayer2.floss_<address>`, since
//! every MPRIS player lives at the same object path.

use std::collections::HashMap;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc::{self, UnboundedSender};
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::{interface, Connection};

const SOCKET: &str = "/var/run/bluetooth/audio/.avrcp_ctrl";
const PATH: &str = "/org/mpris/MediaPlayer2";

/// A line from the stack, parsed.
#[derive(Debug, PartialEq)]
enum Event {
    Connection { addr: String, up: bool },
    Status { addr: String, status: i32 },
    Position { addr: String, length_ms: u64, position_ms: u64 },
    Track { addr: String },
    Attr { addr: String, id: u32, text: String },
    TrackEnd { addr: String },
    Other,
}

fn parse(line: &str) -> Option<Event> {
    let mut f = line.splitn(3, ' ');
    let what = f.next()?;
    if what == "hello" {
        return Some(Event::Other);
    }
    let addr = f.next()?.to_uppercase();
    let rest = f.next().unwrap_or("");
    let mut nums = rest.split(' ');
    Some(match what {
        "connection" => Event::Connection { addr, up: rest == "1" },
        "status" => Event::Status { addr, status: rest.parse().ok()? },
        "position" => Event::Position {
            addr,
            length_ms: nums.next()?.parse().ok()?,
            position_ms: nums.next()?.parse().ok()?,
        },
        "track" => Event::Track { addr },
        "attr" => {
            let (id, text) = rest.split_once(' ').unwrap_or((rest, ""));
            Event::Attr { addr, id: id.parse().ok()?, text: text.to_string() }
        }
        "track_end" => Event::TrackEnd { addr },
        _ => Event::Other,
    })
}

/// btrc_play_status_t -> MPRIS PlaybackStatus.
fn playback_status(status: i32) -> &'static str {
    match status {
        1 | 3 | 4 => "Playing",
        2 => "Paused",
        _ => "Stopped",
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
struct Track {
    title: String,
    artist: String,
    album: String,
    number: Option<i32>,
    genre: String,
    length_ms: Option<u64>,
}

impl Track {
    fn set(&mut self, id: u32, text: &str) {
        match id {
            1 => self.title = text.to_string(),
            2 => self.artist = text.to_string(),
            3 => self.album = text.to_string(),
            4 => self.number = text.parse().ok(),
            6 => self.genre = text.to_string(),
            7 => self.length_ms = text.parse().ok().filter(|&l| l > 0),
            _ => {}
        }
    }
}

struct Root {
    name: String,
}

#[interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    fn raise(&self) {}
    fn quit(&self) {}
    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn can_raise(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn identity(&self) -> String {
        self.name.clone()
    }
    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        vec![]
    }
    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        vec![]
    }
}

struct Player {
    addr: String,
    keys: UnboundedSender<String>,
    status: i32,
    track: Track,
    position_ms: u64,
    /// Changes with each new track, for mpris:trackid.
    track_no: u64,
}

impl Player {
    fn key(&self, k: &str) {
        let _ = self.keys.send(format!("key {} {k}", self.addr));
    }
}

#[interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    fn play(&self) {
        self.key("play");
    }
    fn pause(&self) {
        self.key("pause");
    }
    fn play_pause(&self) {
        self.key(if self.status == 1 { "pause" } else { "play" });
    }
    fn stop(&self) {
        self.key("stop");
    }
    fn next(&self) {
        self.key("next");
    }
    fn previous(&self) {
        self.key("previous");
    }
    fn seek(&self, _offset: i64) {}
    fn set_position(&self, _track: ObjectPath<'_>, _position: i64) {}
    fn open_uri(&self, _uri: &str) {}

    #[zbus(property)]
    fn playback_status(&self) -> String {
        playback_status(self.status).to_string()
    }
    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        let mut m: HashMap<String, OwnedValue> = HashMap::new();
        let path = format!("/org/floss_desktop_user/track/{}", self.track_no);
        if let Ok(p) = ObjectPath::try_from(path) {
            if let Ok(v) = OwnedValue::try_from(Value::from(p)) {
                m.insert("mpris:trackid".into(), v);
            }
        }
        let mut put = |k: &str, v: Value<'_>| {
            if let Ok(v) = OwnedValue::try_from(v) {
                m.insert(k.into(), v);
            }
        };
        let t = &self.track;
        if !t.title.is_empty() {
            put("xesam:title", Value::from(t.title.clone()));
        }
        if !t.artist.is_empty() {
            put("xesam:artist", Value::from(vec![t.artist.clone()]));
        }
        if !t.album.is_empty() {
            put("xesam:album", Value::from(t.album.clone()));
        }
        if !t.genre.is_empty() {
            put("xesam:genre", Value::from(vec![t.genre.clone()]));
        }
        if let Some(n) = t.number {
            put("xesam:trackNumber", Value::from(n));
        }
        if let Some(l) = t.length_ms {
            put("mpris:length", Value::from((l * 1000) as i64));
        }
        m
    }
    #[zbus(property)]
    fn position(&self) -> i64 {
        (self.position_ms * 1000) as i64
    }
    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn volume(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_play(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_seek(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
}

/// One phone's player on its own session-bus connection.
struct Exported {
    conn: Connection,
    /// The track as it is being assembled from attr lines.
    pending: Option<Track>,
}

impl Exported {
    async fn new(addr: &str, keys: UnboundedSender<String>) -> zbus::Result<Exported> {
        let name = crate::phone::name_of(addr).await.unwrap_or_else(|| addr.to_string());
        let conn = Connection::session().await?;
        conn.object_server().at(PATH, Root { name }).await?;
        let player = Player { addr: addr.to_string(), keys, status: 0, track: Track::default(), position_ms: 0, track_no: 0 };
        conn.object_server().at(PATH, player).await?;
        let bus = format!("org.mpris.MediaPlayer2.floss_{}", addr.replace(':', "_"));
        conn.request_name(bus.as_str()).await?;
        log::info!("{addr}: MPRIS player {bus}");
        Ok(Exported { conn, pending: None })
    }

    async fn update(&mut self, ev: Event) -> zbus::Result<()> {
        let iface = self.conn.object_server().interface::<_, Player>(PATH).await?;
        let emitter: &SignalEmitter<'_> = iface.signal_emitter();
        match ev {
            Event::Status { status, .. } => {
                let mut p = iface.get_mut().await;
                if p.status != status {
                    p.status = status;
                    p.playback_status_changed(emitter).await?;
                }
            }
            Event::Position { length_ms, position_ms, .. } => {
                let mut p = iface.get_mut().await;
                p.position_ms = position_ms;
                if length_ms > 0 && p.track.length_ms != Some(length_ms) {
                    p.track.length_ms = Some(length_ms);
                    p.metadata_changed(emitter).await?;
                }
            }
            Event::Track { .. } => self.pending = Some(Track::default()),
            Event::Attr { id, text, .. } => {
                if let Some(t) = self.pending.as_mut() {
                    t.set(id, &text);
                }
            }
            Event::TrackEnd { addr } => {
                if let Some(t) = self.pending.take() {
                    let mut p = iface.get_mut().await;
                    if p.track != t {
                        log::info!("{addr}: now playing {:?} by {:?}", t.title, t.artist);
                        p.track = t;
                        p.track_no += 1;
                        p.position_ms = 0;
                        p.metadata_changed(emitter).await?;
                    }
                }
            }
            Event::Connection { .. } | Event::Other => {}
        }
        Ok(())
    }
}

fn addr_of(ev: &Event) -> Option<&str> {
    match ev {
        Event::Connection { addr, .. }
        | Event::Status { addr, .. }
        | Event::Position { addr, .. }
        | Event::Track { addr }
        | Event::Attr { addr, .. }
        | Event::TrackEnd { addr } => Some(addr),
        Event::Other => None,
    }
}

pub async fn run() {
    loop {
        let Ok(sock) = UnixStream::connect(SOCKET).await else {
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        };
        log::info!("MPRIS: connected to Floss' AVRCP controller");
        let (rd, mut wr) = sock.into_split();
        let mut lines = BufReader::new(rd).lines();
        let (keys_tx, mut keys_rx) = mpsc::unbounded_channel::<String>();
        let mut players: HashMap<String, Exported> = HashMap::new();
        loop {
            tokio::select! {
                line = lines.next_line() => {
                    let Ok(Some(line)) = line else { break };
                    let Some(ev) = parse(&line) else {
                        log::warn!("MPRIS: bad line {line:?}");
                        continue;
                    };
                    let Some(addr) = addr_of(&ev).map(str::to_string) else { continue };
                    if let Event::Connection { up: false, .. } = ev {
                        if players.remove(&addr).is_some() {
                            log::info!("{addr}: MPRIS player gone");
                        }
                        continue;
                    }
                    if !players.contains_key(&addr) {
                        match Exported::new(&addr, keys_tx.clone()).await {
                            Ok(e) => {
                                players.insert(addr.clone(), e);
                                // Ask for what plays now.
                                let _ = keys_tx.send(format!("refresh {addr}"));
                            }
                            Err(e) => {
                                log::warn!("{addr}: MPRIS: {e}");
                                continue;
                            }
                        }
                    }
                    if let Some(p) = players.get_mut(&addr) {
                        if let Err(e) = p.update(ev).await {
                            log::warn!("{addr}: MPRIS: {e}");
                        }
                    }
                }
                Some(k) = keys_rx.recv() => {
                    log::info!("MPRIS: {k}");
                    if wr.write_all(format!("{k}\n").as_bytes()).await.is_err() {
                        break;
                    }
                }
            }
        }
        log::info!("MPRIS: Floss' AVRCP controller went away");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines() {
        let a = "AA:BB:CC:DD:EE:FF".to_string();
        assert_eq!(parse("connection aa:bb:cc:dd:ee:ff 1"), Some(Event::Connection { addr: a.clone(), up: true }));
        assert_eq!(parse("status AA:BB:CC:DD:EE:FF 2"), Some(Event::Status { addr: a.clone(), status: 2 }));
        assert_eq!(
            parse("attr AA:BB:CC:DD:EE:FF 1 Hey Jude"),
            Some(Event::Attr { addr: a.clone(), id: 1, text: "Hey Jude".into() })
        );
        assert_eq!(parse("attr AA:BB:CC:DD:EE:FF 3"), Some(Event::Attr { addr: a.clone(), id: 3, text: "".into() }));
        assert_eq!(
            parse("position AA:BB:CC:DD:EE:FF 180000 4200"),
            Some(Event::Position { addr: a.clone(), length_ms: 180000, position_ms: 4200 })
        );
        assert_eq!(parse("status AA:BB:CC:DD:EE:FF x"), None);
        assert_eq!(playback_status(1), "Playing");
        assert_eq!(playback_status(2), "Paused");
        assert_eq!(playback_status(255), "Stopped");
    }

    #[test]
    fn track() {
        let mut t = Track::default();
        t.set(1, "Title");
        t.set(4, "7");
        t.set(7, "0");
        assert_eq!(t.title, "Title");
        assert_eq!(t.number, Some(7));
        assert_eq!(t.length_ms, None);
    }
}
