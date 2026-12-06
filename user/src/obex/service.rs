//! `org.bluez.obex` on the session bus: Object Push (OPP) both ways.
//!
//! BlueZ' obexd cannot work under Floss: its client opens kernel RFCOMM
//! sockets, and its server registers through bluetoothd's ProfileManager1.
//! This replaces the part desktops use for sending and receiving files,
//! with obexd's object layout, so blueman and other obexd clients work
//! unchanged:
//!
//! - `/` ObjectManager; sessions and transfers appear and vanish there.
//! - `/org/bluez/obex`: Client1 (CreateSession with Target "opp",
//!   RemoveSession) and AgentManager1.
//! - `/org/bluez/obex/client/sessionN`: Session1 and ObjectPush1.SendFile.
//! - `/org/bluez/obex/server/sessionN`: Session1 of a peer pushing to us.
//! - `<session>/transferM`: Transfer1. Status goes queued -> active ->
//!   complete or error (PropertiesChanged); the object goes away after that.
//! - Incoming objects need the registered agent: AuthorizePush(transfer)
//!   returns the path to store it at (relative paths are under the
//!   session's Root, `$XDG_CACHE_HOME/obexd` as with obexd). Without an
//!   agent, pushes are refused.
//!
//! Connections go through Floss' SocketManager (`sockets`). Object Push
//! is offered over RFCOMM and, for GOEP 2.0, over L2CAP with Single
//! Response Mode, which is several times faster: one SDP record names
//! both. Sending uses L2CAP when the peer's record has a PSM.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, RwLock};
use tokio_stream::StreamExt;
use zbus::fdo::{DBusProxy, ObjectManager, RequestNameFlags, RequestNameReply};
use zbus::message::Header;
use zbus::names::{BusName, OwnedUniqueName};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::{interface, proxy, Connection};

use super::proto::{self, Offer, PushHandler};
use super::sockets::{uuid16, Sdp, Socket, Sockets};
use super::Res;

const NAME: &str = "org.bluez.obex";
const ROOT_PATH: &str = "/org/bluez/obex";
const FLOSS: &str = "org.chromium.bluetooth";
const SERVICE_NAME: &str = "OBEX Object Push";
const OPP_TARGET_UUID: &str = "00001105-0000-1000-8000-00805f9b34fb";
/// How long the agent may take to answer AuthorizePush (blueman shows a
/// notification for 30 s).
const AUTHORIZE_TIMEOUT: Duration = Duration::from_secs(60);
/// How often Transferred is announced during a transfer.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

type Client = proto::Client<tokio::net::UnixStream>;

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.obex.Error")]
enum Error {
    #[zbus(error)]
    ZBus(zbus::Error),
    Failed(String),
    InvalidArguments(String),
    NotAuthorized(String),
}

#[proxy(interface = "org.bluez.obex.Agent1")]
trait Agent {
    fn authorize_push(&self, transfer: &ObjectPath<'_>) -> zbus::Result<String>;
    fn cancel(&self) -> zbus::Result<()>;
}

struct Shared {
    bus: Connection,
    sockets: RwLock<Option<Arc<Sockets>>>,
    /// For the peer's L2CAP PSM; `None` without GOEP.
    sdp: RwLock<Option<Arc<Sdp>>>,
    /// The btadapterd (unique name) we are registered with.
    owner: Mutex<Option<String>>,
    agent: Mutex<Option<(OwnedUniqueName, OwnedObjectPath)>>,
    sessions: AtomicU32,
    transfers: AtomicU32,
    /// Client sessions: their OBEX connection, `None` once broken.
    clients: Mutex<HashMap<String, Arc<tokio::sync::Mutex<Option<Client>>>>>,
}

impl Shared {
    fn next_session(&self, kind: &str) -> String {
        format!("{ROOT_PATH}/{kind}/session{}", self.sessions.fetch_add(1, Ordering::Relaxed))
    }
    fn transfer_path(&self, session: &str) -> String {
        format!("{session}/transfer{}", self.transfers.fetch_add(1, Ordering::Relaxed))
    }
}

// --- Objects -----------------------------------------------------------

struct Session {
    source: String,
    destination: String,
    channel: u8,
    root: String,
}

#[interface(name = "org.bluez.obex.Session1")]
impl Session {
    #[zbus(property)]
    fn source(&self) -> String {
        self.source.clone()
    }
    #[zbus(property)]
    fn destination(&self) -> String {
        self.destination.clone()
    }
    #[zbus(property)]
    fn channel(&self) -> u8 {
        self.channel
    }
    #[zbus(property)]
    fn target(&self) -> String {
        OPP_TARGET_UUID.into()
    }
    #[zbus(property)]
    fn root(&self) -> String {
        self.root.clone()
    }
}

struct Transfer {
    status: String,
    name: String,
    size: u64,
    transferred: u64,
    filename: String,
    session: OwnedObjectPath,
    /// Stops the work behind the transfer (the push, or the whole incoming
    /// connection).
    abort: Option<tokio::task::AbortHandle>,
}

#[interface(name = "org.bluez.obex.Transfer1")]
impl Transfer {
    fn cancel(&mut self) -> Result<(), Error> {
        match self.abort.take() {
            Some(a) if self.status == "queued" || self.status == "active" => {
                a.abort();
                Ok(())
            }
            _ => Err(Error::NotAuthorized("transfer is not running".into())),
        }
    }
    #[zbus(property)]
    fn status(&self) -> String {
        self.status.clone()
    }
    #[zbus(property)]
    fn name(&self) -> String {
        self.name.clone()
    }
    #[zbus(property)]
    fn size(&self) -> u64 {
        self.size
    }
    #[zbus(property)]
    fn transferred(&self) -> u64 {
        self.transferred
    }
    #[zbus(property)]
    fn filename(&self) -> String {
        self.filename.clone()
    }
    #[zbus(property)]
    fn session(&self) -> OwnedObjectPath {
        self.session.clone()
    }
}

/// Sets a transfer's status and announces it; a final status also removes
/// the object.
async fn set_status(bus: &Connection, path: &str, status: &str, transferred: Option<u64>) {
    let Ok(iface) = bus.object_server().interface::<_, Transfer>(path).await else { return };
    {
        let mut t = iface.get_mut().await;
        if let Some(n) = transferred {
            if t.transferred != n {
                t.transferred = n;
                let _ = t.transferred_changed(iface.signal_emitter()).await;
            }
        }
        t.status = status.into();
        let _ = t.status_changed(iface.signal_emitter()).await;
    }
    if status == "complete" || status == "error" {
        let _ = bus.object_server().remove::<Transfer, _>(path).await;
    }
}

/// Announces Transferred while `counter` changes, until dropped.
fn spawn_progress(bus: Connection, path: String, counter: Arc<AtomicU64>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last = 0;
        let mut tick = tokio::time::interval(PROGRESS_INTERVAL);
        loop {
            tick.tick().await;
            let n = counter.load(Ordering::Relaxed);
            if n == last {
                continue;
            }
            last = n;
            let Ok(iface) = bus.object_server().interface::<_, Transfer>(path.as_str()).await else { return };
            let mut t = iface.get_mut().await;
            t.transferred = n;
            let _ = t.transferred_changed(iface.signal_emitter()).await;
        }
    })
}

struct ObjectPush {
    sh: Arc<Shared>,
    path: String,
}

#[interface(name = "org.bluez.obex.ObjectPush1")]
impl ObjectPush {
    async fn send_file(&self, sourcefile: String) -> Result<(OwnedObjectPath, HashMap<String, OwnedValue>), Error> {
        let meta = std::fs::metadata(&sourcefile).map_err(|e| Error::InvalidArguments(format!("{sourcefile}: {e}")))?;
        if !meta.is_file() {
            return Err(Error::InvalidArguments(format!("{sourcefile}: not a file")));
        }
        let name = std::path::Path::new(&sourcefile)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let client = self.sh.clients.lock().unwrap().get(&self.path).cloned().ok_or(Error::Failed("session is gone".into()))?;
        let tpath = self.sh.transfer_path(&self.path);
        let session = OwnedObjectPath::try_from(self.path.clone()).map_err(zbus::Error::from)?;
        let size = meta.len();

        let bus = self.sh.bus.clone();
        let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
        let task = {
            let (bus, tpath, name, file) = (bus.clone(), tpath.clone(), name.clone(), sourcefile.clone());
            tokio::spawn(async move {
                // Registered before the work starts.
                let _ = go_rx.await;
                let mut guard = client.lock().await;
                // Taken out while in use: if Cancel aborts us mid-packet,
                // the OBEX connection is out of step and goes with the task.
                let Some(mut c) = guard.take() else {
                    set_status(&bus, &tpath, "error", None).await;
                    return;
                };
                let data = match tokio::fs::File::open(&file).await {
                    Ok(f) => f,
                    Err(e) => {
                        log::warn!("{file}: {e}");
                        *guard = Some(c);
                        set_status(&bus, &tpath, "error", None).await;
                        return;
                    }
                };
                set_status(&bus, &tpath, "active", None).await;
                let counter = Arc::new(AtomicU64::new(0));
                let progress = spawn_progress(bus.clone(), tpath.clone(), counter.clone());
                let r = c.put(&name, None, size, data, |n| counter.store(n, Ordering::Relaxed)).await;
                progress.abort();
                match r {
                    Ok(()) => {
                        *guard = Some(c);
                        log::info!("sent {file} ({size} bytes)");
                        set_status(&bus, &tpath, "complete", Some(size)).await;
                    }
                    Err(e) => {
                        // Refused objects leave the connection usable.
                        if matches!(e, proto::PushError::Refused(_)) {
                            *guard = Some(c);
                        }
                        log::warn!("sending {file}: {e}");
                        set_status(&bus, &tpath, "error", None).await;
                    }
                }
            })
        };
        let t = Transfer {
            status: "queued".into(),
            name: name.clone(),
            size,
            transferred: 0,
            filename: sourcefile.clone(),
            session: session.clone(),
            abort: Some(task.abort_handle()),
        };
        bus.object_server().at(tpath.as_str(), t).await?;
        let _ = go_tx.send(());
        // A cancelled task never reaches its own status update.
        let watch_bus = bus.clone();
        let watch_path = tpath.clone();
        tokio::spawn(async move {
            if let Err(e) = task.await {
                if e.is_cancelled() {
                    log::info!("transfer {watch_path} cancelled");
                    set_status(&watch_bus, &watch_path, "error", None).await;
                }
            }
        });

        let props = HashMap::from([
            ("Status".to_string(), owned("queued")),
            ("Name".to_string(), owned(name.as_str())),
            ("Size".to_string(), OwnedValue::from(size)),
            ("Filename".to_string(), owned(sourcefile.as_str())),
            ("Session".to_string(), Value::from(session.clone()).try_into().map_err(zbus::Error::from)?),
            ("Transferred".to_string(), OwnedValue::from(0u64)),
        ]);
        Ok((OwnedObjectPath::try_from(tpath).map_err(zbus::Error::from)?, props))
    }

    fn pull_business_card(&self, _target: String) -> Result<(), Error> {
        Err(Error::Failed("not supported".into()))
    }
    fn exchange_business_cards(&self, _client: String, _target: String) -> Result<(), Error> {
        Err(Error::Failed("not supported".into()))
    }
}

fn owned(s: &str) -> OwnedValue {
    OwnedValue::from(zbus::zvariant::Str::from(s.to_string()))
}

struct ClientIface {
    sh: Arc<Shared>,
}

#[interface(name = "org.bluez.obex.Client1")]
impl ClientIface {
    async fn create_session(&self, destination: String, args: HashMap<String, OwnedValue>) -> Result<OwnedObjectPath, Error> {
        let target = args.get("Target").and_then(|v| <&str>::try_from(v).ok()).unwrap_or("").to_lowercase();
        if target != "opp" && target != OPP_TARGET_UUID {
            return Err(Error::InvalidArguments(format!("target {target:?} not supported (only opp)")));
        }
        let source = args.get("Source").and_then(|v| <&str>::try_from(v).ok()).unwrap_or("").to_string();
        let sockets = self.sh.sockets.read().await.clone().ok_or(Error::Failed("Bluetooth is not available".into()))?;
        let addr = destination.to_uppercase();
        log::info!("connecting to {addr} for Object Push");
        let sdp = self.sh.sdp.read().await.clone();
        let psm = match &sdp {
            Some(sdp) => sdp.opp_psm(&addr).await,
            None => None,
        };
        let l2cap = match psm {
            Some(psm) => match sockets.connect_l2cap(&addr, psm).await {
                Ok(s) => Some(s),
                Err(e) => {
                    log::info!("{addr}: L2CAP to PSM {psm} failed ({e}); trying RFCOMM");
                    None
                }
            },
            None => None,
        };
        let sock = match l2cap {
            Some(s) => s,
            None => sockets
                .connect(&addr, uuid16(proto::OPP_UUID16))
                .await
                .map_err(|e| Error::Failed(format!("Unable to connect: {e}")))?,
        };
        let (channel, srm) = (sock.channel, sock.l2cap);
        log::info!("{addr}: Object Push over {}", if srm { "L2CAP with SRM" } else { "RFCOMM" });
        let stream = sock.into_stream().map_err(|e| Error::Failed(e.to_string()))?;
        let client = proto::Client::connect(stream, srm).await.map_err(|e| Error::Failed(format!("OBEX connect: {e}")))?;

        let path = self.sh.next_session("client");
        self.sh.clients.lock().unwrap().insert(path.clone(), Arc::new(tokio::sync::Mutex::new(Some(client))));
        let srv = self.sh.bus.object_server();
        srv.at(path.as_str(), Session { source, destination: addr, channel: channel as u8, root: String::new() })
            .await?;
        srv.at(path.as_str(), ObjectPush { sh: self.sh.clone(), path: path.clone() }).await?;
        log::info!("session {path} open");
        Ok(OwnedObjectPath::try_from(path).map_err(zbus::Error::from)?)
    }

    async fn remove_session(&self, session: OwnedObjectPath) -> Result<(), Error> {
        let path = session.as_str().to_string();
        let Some(client) = self.sh.clients.lock().unwrap().remove(&path) else {
            return Err(Error::InvalidArguments(format!("{path}: no such session")));
        };
        let srv = self.sh.bus.object_server();
        let _ = srv.remove::<ObjectPush, _>(path.as_str()).await;
        let _ = srv.remove::<Session, _>(path.as_str()).await;
        // Let a running transfer finish its packet; then say goodbye.
        tokio::spawn(async move {
            if let Some(c) = client.lock().await.take() {
                c.disconnect().await;
            }
        });
        log::info!("session {path} closed");
        Ok(())
    }
}

struct AgentManager {
    sh: Arc<Shared>,
}

#[interface(name = "org.bluez.obex.AgentManager1")]
impl AgentManager {
    fn register_agent(&self, agent: OwnedObjectPath, #[zbus(header)] hdr: Header<'_>) -> Result<(), Error> {
        let sender = hdr.sender().ok_or(Error::Failed("no sender".into()))?.to_owned();
        log::info!("OBEX agent {sender} {}", agent.as_str());
        *self.sh.agent.lock().unwrap() = Some((sender.into(), agent));
        Ok(())
    }
    fn unregister_agent(&self, agent: OwnedObjectPath, #[zbus(header)] hdr: Header<'_>) -> Result<(), Error> {
        let mut a = self.sh.agent.lock().unwrap();
        match &*a {
            Some((s, p)) if hdr.sender().map(|x| x.as_str()) == Some(s.as_str()) && *p == agent => {
                *a = None;
                Ok(())
            }
            _ => Err(Error::Failed("not registered".into())),
        }
    }
}

// --- Incoming pushes ---------------------------------------------------

struct Incoming {
    sh: Arc<Shared>,
    session: OwnedObjectPath,
    root: PathBuf,
    /// The connection's task, for Transfer1.Cancel.
    abort: tokio::task::AbortHandle,
    current: Option<(String, Arc<AtomicU64>, tokio::task::JoinHandle<()>)>,
}

impl Incoming {
    /// Asks the agent where to store an object; `None` refuses it.
    async fn authorize(&self, tpath: &str) -> Option<PathBuf> {
        let Some((name, path)) = self.sh.agent.lock().unwrap().clone() else {
            log::info!("incoming object refused: no OBEX agent registered");
            return None;
        };
        let agent = AgentProxy::builder(&self.sh.bus).destination(name).ok()?.path(path).ok()?.build().await.ok()?;
        let tpath = ObjectPath::try_from(tpath).ok()?;
        match tokio::time::timeout(AUTHORIZE_TIMEOUT, agent.authorize_push(&tpath)).await {
            Ok(Ok(p)) => {
                let p = PathBuf::from(p);
                Some(if p.is_absolute() { p } else { self.root.join(p) })
            }
            Ok(Err(e)) => {
                log::info!("agent refused the object: {e}");
                None
            }
            Err(_) => {
                log::info!("agent did not answer");
                let _ = agent.cancel().await;
                None
            }
        }
    }
}

impl PushHandler for Incoming {
    type Out = tokio::fs::File;

    fn offer(&mut self, offer: &Offer) -> impl std::future::Future<Output = Option<tokio::fs::File>> + Send {
        let offer = offer.clone();
        async move {
            let tpath = self.sh.transfer_path(self.session.as_str());
            // Like obexd: no directories in the peer's name.
            let name = std::path::Path::new(&offer.name)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "file".into());
            log::info!("incoming object {name:?} ({} bytes)", offer.length.unwrap_or(0));
            let t = Transfer {
                status: "queued".into(),
                name: name.clone(),
                size: offer.length.unwrap_or(0),
                transferred: 0,
                filename: String::new(),
                session: self.session.clone(),
                abort: Some(self.abort.clone()),
            };
            self.sh.bus.object_server().at(tpath.as_str(), t).await.ok()?;
            let Some(dest) = self.authorize(&tpath).await else {
                set_status(&self.sh.bus, &tpath, "error", None).await;
                return None;
            };
            let file = match tokio::fs::File::create(&dest).await {
                Ok(f) => f,
                Err(e) => {
                    log::warn!("{}: {e}", dest.display());
                    set_status(&self.sh.bus, &tpath, "error", None).await;
                    return None;
                }
            };
            if let Ok(iface) = self.sh.bus.object_server().interface::<_, Transfer>(tpath.as_str()).await {
                let mut t = iface.get_mut().await;
                t.filename = dest.to_string_lossy().into_owned();
                let _ = t.filename_changed(iface.signal_emitter()).await;
            }
            set_status(&self.sh.bus, &tpath, "active", None).await;
            log::info!("receiving into {}", dest.display());
            let counter = Arc::new(AtomicU64::new(0));
            let progress = spawn_progress(self.sh.bus.clone(), tpath.clone(), counter.clone());
            self.current = Some((tpath, counter, progress));
            Some(file)
        }
    }

    fn progress(&mut self, written: u64) {
        if let Some((_, c, _)) = &self.current {
            c.store(written, Ordering::Relaxed);
        }
    }

    fn finished(&mut self, ok: bool) -> impl std::future::Future<Output = ()> + Send {
        let cur = self.current.take();
        let bus = self.sh.bus.clone();
        async move {
            let Some((tpath, counter, progress)) = cur else { return };
            progress.abort();
            let n = counter.load(Ordering::Relaxed);
            log::info!("incoming object {}: {n} bytes", if ok { "complete" } else { "failed" });
            set_status(&bus, &tpath, if ok { "complete" } else { "error" }, Some(n)).await;
        }
    }
}

fn root_dir() -> PathBuf {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    cache.join("obexd")
}

/// One peer pushing to us: a server session for as long as the connection
/// lasts.
async fn serve_incoming(sh: Arc<Shared>, sock: Socket) {
    let root = root_dir();
    if let Err(e) = std::fs::create_dir_all(&root) {
        log::warn!("{}: {e}", root.display());
    }
    let path = sh.next_session("server");
    let Ok(session) = OwnedObjectPath::try_from(path.clone()) else { return };
    let addr = sock.addr.clone();
    let srm = sock.l2cap;
    let stream = match sock.into_stream() {
        Ok(s) => s,
        Err(e) => {
            log::warn!("incoming connection: {e}");
            return;
        }
    };
    let srv = sh.bus.object_server();
    let s = Session { source: String::new(), destination: addr.clone(), channel: 0, root: root.to_string_lossy().into_owned() };
    if srv.at(path.as_str(), s).await.is_err() {
        return;
    }
    // Run the connection in its own task so Cancel can abort it.
    let (abort_tx, abort_rx) = tokio::sync::oneshot::channel();
    let sh2 = sh.clone();
    let task = tokio::spawn(async move {
        let Ok(abort) = abort_rx.await else { return };
        let mut h = Incoming { sh: sh2, session, root, abort, current: None };
        if let Err(e) = proto::serve(stream, &mut h, srm).await {
            log::info!("OBEX connection from {addr}: {e}");
        }
        // An aborted object that never reached finished().
        h.finished(false).await;
    });
    let _ = abort_tx.send(task.abort_handle());
    let _ = task.await;
    let _ = srv.remove::<Session, _>(path.as_str()).await;
}

// --- SDP record for GOEP 2.0 ------------------------------------------

/// Where the handle of our SDP record is kept, with the btadapterd it
/// belongs to: Floss keeps the records of clients that went away.
fn record_file() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("floss-desktop-user-opp-sdp"))
}

/// Opens RFCOMM and L2CAP listeners and publishes one Object Push record
/// naming both. The `Sdp` is for searches, if its callbacks reach us.
async fn goep(system: &Connection, hci: i32, sockets: &Sockets, owner: &str) -> Res<Option<Sdp>> {
    let sdp = Sdp::register(system, hci).await?;
    if let Some(f) = record_file() {
        if let Ok(old) = std::fs::read_to_string(&f) {
            if let Some((o, h)) = old.trim().split_once(' ') {
                if o == owner {
                    if let Ok(h) = h.parse() {
                        let removed = sdp.remove_record(h).await;
                        log::info!("stale Object Push record {h:#x}: removed {removed}");
                    }
                }
            }
            let _ = std::fs::remove_file(&f);
        }
    }
    let (rid, channel) = sockets.listen_rfcomm_bare().await?;
    let (lid, psm) = match sockets.listen_l2cap().await {
        Ok(l) => l,
        Err(e) => {
            sockets.close(rid).await;
            return Err(e);
        }
    };
    match sdp.create_opp_record(SERVICE_NAME, channel, psm).await {
        Ok(Some(handle)) => {
            if let Some(f) = record_file() {
                let _ = std::fs::write(f, format!("{owner} {handle}\n"));
            }
            log::info!("Object Push listening on hci{hci}: RFCOMM {channel}, L2CAP PSM {psm:#x} (record {handle:#x})");
            Ok(Some(sdp))
        }
        Ok(None) => {
            // The record is there, so keep the listeners; but no callbacks
            // means no SDP searches either.
            log::warn!(
                "Object Push listening on hci{hci}: RFCOMM {channel}, L2CAP PSM {psm:#x}; Floss' BluetoothCallback \
                 does not reach us (system bus policy?): sending stays on RFCOMM, the record stays after we exit"
            );
            Ok(None)
        }
        Err(e) => {
            sockets.close(rid).await;
            sockets.close(lid).await;
            Err(e)
        }
    }
}

// --- Main loop ---------------------------------------------------------

/// Serves `org.bluez.obex` and keeps the OPP listener registered with
/// whichever btadapterd is on the system bus.
pub async fn run() -> Res {
    let bus = Connection::session().await?;
    let sh = Arc::new(Shared {
        bus: bus.clone(),
        sockets: RwLock::new(None),
        sdp: RwLock::new(None),
        owner: Mutex::new(None),
        agent: Mutex::new(None),
        sessions: AtomicU32::new(0),
        transfers: AtomicU32::new(0),
        clients: Mutex::new(HashMap::new()),
    });
    let srv = bus.object_server();
    srv.at("/", ObjectManager).await?;
    srv.at(ROOT_PATH, ClientIface { sh: sh.clone() }).await?;
    srv.at(ROOT_PATH, AgentManager { sh: sh.clone() }).await?;
    match bus.request_name_with_flags(NAME, RequestNameFlags::DoNotQueue.into()).await {
        Ok(RequestNameReply::PrimaryOwner) | Ok(RequestNameReply::AlreadyOwner) => {}
        Ok(r) => return Err(format!("{NAME} is taken ({r:?}); is obexd running?").into()),
        Err(e) => return Err(format!("{NAME}: {e}; is obexd running?").into()),
    }
    log::info!("serving {NAME} (Object Push)");

    let system = Connection::system().await?;
    let dbus = DBusProxy::new(&system).await?;
    let mut owners = dbus.receive_name_owner_changed_with_args(&[(0, FLOSS)]).await?;
    let (in_tx, mut incoming) = mpsc::unbounded_channel();
    if dbus.name_has_owner(BusName::try_from(FLOSS)?).await? {
        attach(&sh, &system, &dbus, &in_tx).await;
    }
    loop {
        tokio::select! {
            Some(sig) = owners.next() => {
                let args = sig.args()?;
                // The owner we are attached to, announced once more.
                let new = args.new_owner().as_ref().map(|n| n.to_string());
                if new.is_some() && new == *sh.owner.lock().unwrap() && sh.sockets.read().await.is_some() {
                    continue;
                }
                *sh.sockets.write().await = None;
                *sh.sdp.write().await = None;
                if args.new_owner().is_some() {
                    attach(&sh, &system, &dbus, &in_tx).await;
                }
            }
            Some(sock) = incoming.recv() => {
                tokio::spawn(serve_incoming(sh.clone(), sock));
            }
            else => return Ok(()),
        }
    }
}

/// Registers with btadapterd and publishes the OPP service. btadapterd
/// takes its name before all its objects exist, hence the retries.
async fn attach(sh: &Shared, system: &Connection, dbus: &DBusProxy<'_>, incoming: &mpsc::UnboundedSender<Socket>) {
    for attempt in 0..20 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let r: Res = async {
            let hci = crate::floss::enabled_hci(system).await?;
            let sockets = Sockets::register(system, hci, incoming.clone()).await?;
            let owner = dbus.get_name_owner(BusName::try_from(FLOSS)?).await?.to_string();
            match goep(system, hci, &sockets, &owner).await {
                Ok(sdp) => {
                    *sh.sdp.write().await = sdp.map(Arc::new);
                }
                Err(e) => {
                    log::warn!("Object Push over L2CAP unavailable ({e}); RFCOMM only");
                    sockets.listen(SERVICE_NAME, uuid16(proto::OPP_UUID16)).await?;
                    log::info!("Object Push listening on hci{hci} (RFCOMM)");
                }
            }
            *sh.sockets.write().await = Some(Arc::new(sockets));
            *sh.owner.lock().unwrap() = Some(owner);
            Ok(())
        }
        .await;
        match r {
            Ok(()) => return,
            Err(e) => log::debug!("OBEX attach attempt {attempt}: {e}"),
        }
    }
    log::warn!("could not register Object Push with Floss; waiting for btadapterd to restart");
}
