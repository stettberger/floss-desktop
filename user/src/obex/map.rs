//! Message Access, client side (MCE): the phone's messages (SMS, MMS) as
//! obexd's `org.bluez.obex.MessageAccess1` on a client session
//! (CreateSession with Target "map"), each listed message as a
//! `org.bluez.obex.Message1` object below it.
//!
//! The phone reports new messages through our notification server (MNS):
//! it connects back to the RFCOMM service we publish (`MNS_UUID16`) and
//! PUTs event reports. A new message in the inbox becomes a Message1 object
//! and a desktop notification with sender and text.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncWrite};
use zbus::interface;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use super::proto::{self, app_params, op, read_request, rsp, write_packet, Header, Packet};
use super::service::{exchange, owned, transfer, ClientRef, Error, Shared};
use super::sockets::Socket;
use super::xml;

pub const MAS_UUID16: u16 = 0x1132;
pub const MAS_UUID: &str = "00001132-0000-1000-8000-00805f9b34fb";
pub const MNS_UUID16: u16 = 0x1133;
pub const MNS_NAME: &str = "MAP Message Notification Service";
const MAS_TARGET: &str = "bb582b40-420c-11db-b0de-0800200c9a66";
const MNS_TARGET: &str = "bb582b41-420c-11db-b0de-0800200c9a66";

/// Application parameter tags (MAP 1.4, 6.3.1).
mod tag {
    pub const MAX_LIST_COUNT: u8 = 0x01;
    pub const LIST_START_OFFSET: u8 = 0x02;
    pub const FILTER_MESSAGE_TYPE: u8 = 0x03;
    pub const FILTER_PERIOD_BEGIN: u8 = 0x04;
    pub const FILTER_PERIOD_END: u8 = 0x05;
    pub const FILTER_READ_STATUS: u8 = 0x06;
    pub const FILTER_RECIPIENT: u8 = 0x07;
    pub const FILTER_ORIGINATOR: u8 = 0x08;
    pub const FILTER_PRIORITY: u8 = 0x09;
    pub const ATTACHMENT: u8 = 0x0A;
    pub const TRANSPARENT: u8 = 0x0B;
    pub const RETRY: u8 = 0x0C;
    pub const NOTIFICATION_STATUS: u8 = 0x0E;
    pub const PARAMETER_MASK: u8 = 0x10;
    pub const SUBJECT_LENGTH: u8 = 0x13;
    pub const CHARSET: u8 = 0x14;
    pub const STATUS_INDICATOR: u8 = 0x17;
    pub const STATUS_VALUE: u8 = 0x18;
}

/// Charset "UTF-8" (the other value, 0, is the phone's native encoding).
const UTF8: u8 = 1;
/// The filler body of PUTs that carry only parameters.
const FILLER: &[u8] = &[0x30];

const FILTER_FIELDS: &[&str] = &[
    "subject", "timestamp", "sender", "sender-address", "recipient", "recipient-address", "type", "size",
    "status", "text", "attachment", "priority", "read", "sent", "protected", "replyto",
];

pub fn connect_headers() -> Vec<Header> {
    vec![Header::Target(proto::uuid_bytes(MAS_TARGET))]
}

// --- Parsing ---------------------------------------------------------------

/// A message listing entry's properties, as obexd names them.
pub fn listing_props(a: &HashMap<String, String>, folder: &str) -> HashMap<String, OwnedValue> {
    let mut p = HashMap::new();
    let s = |k: &str| a.get(k).cloned().unwrap_or_default();
    let yes = |k: &str| a.get(k).is_some_and(|v| v.eq_ignore_ascii_case("yes"));
    let num = |k: &str| a.get(k).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    p.insert("Folder".into(), owned(folder));
    p.insert("Subject".into(), owned(&s("subject")));
    p.insert("Timestamp".into(), owned(&s("datetime")));
    p.insert("Sender".into(), owned(&s("sender_name")));
    p.insert("SenderAddress".into(), owned(&s("sender_addressing")));
    p.insert("ReplyTo".into(), owned(&s("replyto_addressing")));
    p.insert("Recipient".into(), owned(&s("recipient_name")));
    p.insert("RecipientAddress".into(), owned(&s("recipient_addressing")));
    p.insert("Type".into(), owned(&msg_type(&s("type"))));
    p.insert("Size".into(), OwnedValue::from(num("size")));
    p.insert("AttachmentSize".into(), OwnedValue::from(num("attachment_size")));
    p.insert("Text".into(), OwnedValue::from(yes("text")));
    p.insert("Status".into(), owned(&reception(&s("reception_status"))));
    p.insert("Priority".into(), OwnedValue::from(yes("priority")));
    p.insert("Read".into(), OwnedValue::from(yes("read")));
    p.insert("Sent".into(), OwnedValue::from(yes("sent")));
    p.insert("Protected".into(), OwnedValue::from(yes("protected")));
    p
}

/// MAP's message types in obexd's spelling.
fn msg_type(t: &str) -> String {
    match t.to_uppercase().as_str() {
        "SMS_GSM" => "sms-gsm",
        "SMS_CDMA" => "sms-cdma",
        "MMS" => "mms",
        "EMAIL" => "email",
        "IM" => "im",
        _ => "",
    }
    .into()
}

fn reception(s: &str) -> String {
    match s {
        "complete" => "complete",
        "fractioned" => "fractioned",
        "notification" => "notification",
        _ => "",
    }
    .into()
}

/// The parts of a bMessage the desktop shows: sender (name, number) and
/// the text.
#[derive(Debug, Default, PartialEq)]
pub struct BMessage {
    pub name: String,
    pub number: String,
    pub text: String,
}

pub fn parse_bmessage(data: &[u8]) -> BMessage {
    let doc = String::from_utf8_lossy(data);
    let mut m = BMessage::default();
    let (mut depth_vcard, mut in_env, mut in_msg) = (false, false, false);
    let mut text = Vec::new();
    for line in doc.split("\r\n").flat_map(|l| l.split('\n')) {
        if in_msg {
            if line == "END:MSG" {
                in_msg = false;
            } else {
                text.push(line);
            }
            continue;
        }
        match line {
            "BEGIN:VCARD" if !in_env => depth_vcard = true,
            "END:VCARD" => depth_vcard = false,
            "BEGIN:BENV" => in_env = true,
            "BEGIN:MSG" => in_msg = true,
            _ if depth_vcard => {
                let (key, value) = line.split_once(':').unwrap_or((line, ""));
                let key = key.split(';').next().unwrap_or("");
                match key {
                    "FN" if !value.is_empty() => m.name = value.to_string(),
                    "N" if m.name.is_empty() => {
                        m.name = value.split(';').filter(|s| !s.is_empty()).rev().collect::<Vec<_>>().join(" ")
                    }
                    "TEL" if m.number.is_empty() => m.number = value.to_string(),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    m.text = text.join("\n").trim_end().to_string();
    m
}

/// A folder path after SetFolder(`name`), from `current`.
fn walk(current: &[String], name: &str) -> Result<Vec<String>, Error> {
    let mut out: Vec<String> = if name.starts_with('/') { vec![] } else { current.to_vec() };
    for part in name.split('/').filter(|p| !p.is_empty()) {
        if part == ".." {
            if out.pop().is_none() {
                return Err(Error::InvalidArguments("already at the root".into()));
            }
        } else {
            out.push(part.to_string());
        }
    }
    Ok(out)
}

fn path_safe(handle: &str) -> bool {
    !handle.is_empty() && handle.chars().all(|c| c.is_ascii_alphanumeric())
}

// --- Sessions --------------------------------------------------------------

pub struct Mas {
    sh: Arc<Shared>,
    session: String,
    addr: String,
    client: ClientRef,
    /// The phone-side folder SetFolder walked to.
    folder: Mutex<Vec<String>>,
    /// Exported Message1 objects by handle.
    messages: Mutex<HashMap<String, String>>,
}

impl Mas {
    fn message_path(&self, handle: &str) -> String {
        format!("{}/message{handle}", self.session)
    }

    /// Exports (or refreshes) the Message1 object of `handle`.
    async fn export(self: &Arc<Self>, handle: &str, props: HashMap<String, OwnedValue>) -> Option<OwnedObjectPath> {
        if !path_safe(handle) {
            return None;
        }
        let path = self.message_path(handle);
        let srv = self.sh.bus.object_server();
        if let Ok(iface) = srv.interface::<_, Message>(path.as_str()).await {
            iface.get_mut().await.props.extend(props);
        } else {
            let m = Message { mas: self.clone(), handle: handle.to_string(), props };
            srv.at(path.as_str(), m).await.ok()?;
            self.messages.lock().unwrap().insert(handle.to_string(), path.clone());
        }
        OwnedObjectPath::try_from(path).ok()
    }

    async fn unexport(&self, handle: &str) {
        let path = self.messages.lock().unwrap().remove(handle);
        if let Some(path) = path {
            let _ = self.sh.bus.object_server().remove::<Message, _>(path.as_str()).await;
        }
    }

    /// SetMessageStatus: indicator 0 read, 1 deleted.
    async fn set_status(&self, handle: &str, indicator: u8, value: bool) -> Result<(), Error> {
        let handle = handle.to_string();
        exchange(&self.client, move |c| {
            Box::pin(async move {
                let headers = vec![
                    Header::Name(handle),
                    Header::Type("x-bt/messageStatus".into()),
                    app_params(&[(tag::STATUS_INDICATOR, vec![indicator]), (tag::STATUS_VALUE, vec![u8::from(value)])]),
                ];
                c.put_object(headers, FILLER).await.map(|_| ())
            })
        })
        .await
    }

    async fn get_message(&self, handle: &str, attachment: bool) -> Result<Vec<u8>, Error> {
        let handle = handle.to_string();
        exchange(&self.client, move |c| Box::pin(async move { c.get(get_headers(handle, attachment)).await.map(|(b, _)| b) }))
            .await
    }

    /// An event report from the phone's MNS connection.
    async fn event(self: &Arc<Self>, ev: &HashMap<String, String>) {
        let kind = ev.get("type").map(String::as_str).unwrap_or("");
        let handle = ev.get("handle").cloned().unwrap_or_default();
        let folder = ev.get("folder").cloned().unwrap_or_default();
        log::info!("{}: MAP event {kind} {handle} in {folder:?}", self.addr);
        match kind {
            "NewMessage" => {
                let mut props = HashMap::new();
                props.insert("Folder".to_string(), owned(&format!("/{}", folder.to_lowercase())));
                props.insert("Type".to_string(), owned(&msg_type(ev.get("msg_type").map(String::as_str).unwrap_or(""))));
                props.insert("Read".to_string(), OwnedValue::from(false));
                if let Some(s) = ev.get("subject") {
                    props.insert("Subject".to_string(), owned(s));
                }
                if let Some(s) = ev.get("sender_name") {
                    props.insert("Sender".to_string(), owned(s));
                }
                self.export(&handle, props).await;
                if folder.to_lowercase().ends_with("inbox") {
                    let me = self.clone();
                    tokio::spawn(async move { me.notify_new(&handle).await });
                }
            }
            "MessageDeleted" => self.unexport(&handle).await,
            "ReadStatusChanged" => {
                if let Some(r) = ev.get("read_status") {
                    let read = r.eq_ignore_ascii_case("yes");
                    self.export(&handle, HashMap::from([("Read".to_string(), OwnedValue::from(read))])).await;
                }
            }
            "MessageShift" => {
                self.export(&handle, HashMap::from([("Folder".to_string(), owned(&format!("/{}", folder.to_lowercase())))]))
                    .await;
            }
            _ => {}
        }
    }

    /// Fetches a new message and shows it as a desktop notification.
    async fn notify_new(self: Arc<Self>, handle: &str) {
        let data = match self.get_message(handle, false).await {
            Ok(d) => d,
            Err(e) => {
                log::warn!("{}: new message {handle}: {e}", self.addr);
                return;
            }
        };
        let m = parse_bmessage(&data);
        let from = if m.name.is_empty() { m.number.clone() } else { m.name.clone() };
        log::info!("{}: new message from {from:?} ({} characters)", self.addr, m.text.chars().count());
        let props = HashMap::from([
            ("Sender".to_string(), owned(&m.name)),
            ("SenderAddress".to_string(), owned(&m.number)),
        ]);
        self.export(handle, props).await;
        let _ = self.sh.bus.emit_signal(
            None::<()>,
            self.message_path(handle).as_str(),
            "org.floss_desktop_user.Message",
            "Received",
            &(from.as_str(), m.text.as_str()),
        ).await;
        notify(&self.sh.bus, &from, &m.text).await;
    }
}

fn get_headers(handle: String, attachment: bool) -> Vec<Header> {
    vec![
        Header::Name(handle),
        Header::Type("x-bt/message".into()),
        app_params(&[(tag::ATTACHMENT, vec![u8::from(attachment)]), (tag::CHARSET, vec![UTF8])]),
    ]
}

#[zbus::proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait Notifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<&str, Value<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;
}

async fn notify(bus: &zbus::Connection, from: &str, text: &str) {
    let Ok(n) = NotificationsProxy::new(bus).await else { return };
    let hints = HashMap::from([("category", Value::from("im.received")), ("desktop-entry", Value::from("blueman"))]);
    let summary = if from.is_empty() { "New message".to_string() } else { format!("Message from {from}") };
    if let Err(e) = n.notify("Bluetooth", 0, "phone", &summary, text, &[], hints, -1).await {
        log::debug!("notification: {e}");
    }
}

/// Exports MessageAccess1 on a new MAP session and asks the phone for
/// event reports if our MNS is listening.
pub async fn open(sh: &Arc<Shared>, session: &str, addr: &str, client: ClientRef, notifications: bool) -> Result<(), Error> {
    let mas = Arc::new(Mas {
        sh: sh.clone(),
        session: session.to_string(),
        addr: addr.to_string(),
        client,
        folder: Mutex::new(vec![]),
        messages: Mutex::new(HashMap::new()),
    });
    sh.bus.object_server().at(session, MessageAccess { mas: mas.clone() }).await?;
    sh.mas.lock().unwrap().insert(session.to_string(), mas.clone());
    if notifications {
        let r = exchange(&mas.client, |c| {
            Box::pin(async move {
                let headers = vec![
                    Header::Type("x-bt/MAP-NotificationRegistration".into()),
                    app_params(&[(tag::NOTIFICATION_STATUS, vec![1])]),
                ];
                c.put_object(headers, FILLER).await.map(|_| ())
            })
        })
        .await;
        match r {
            Ok(()) => log::info!("{addr}: message notifications on"),
            Err(e) => log::warn!("{addr}: message notifications: {e:?}"),
        }
    }
    Ok(())
}

/// The MAP session we keep open to `addr`, if any.
pub fn kept_session(sh: &Shared, addr: &str) -> Option<String> {
    let kept = sh.kept.lock().unwrap();
    sh.mas.lock().unwrap().values().find(|m| m.addr.eq_ignore_ascii_case(addr) && kept.contains(&m.session)).map(|m| m.session.clone())
}

/// Takes down a MAP session's objects.
pub async fn close(sh: &Arc<Shared>, session: &str) {
    let Some(mas) = sh.mas.lock().unwrap().remove(session) else { return };
    let srv = sh.bus.object_server();
    let paths: Vec<String> = mas.messages.lock().unwrap().drain().map(|(_, p)| p).collect();
    for p in paths {
        let _ = srv.remove::<Message, _>(p.as_str()).await;
    }
    let _ = srv.remove::<MessageAccess, _>(session).await;
}

// --- D-Bus objects ---------------------------------------------------------

fn u16_of(v: &OwnedValue) -> Option<u16> {
    u16::try_from(v).ok().or_else(|| u32::try_from(v).ok().and_then(|x| u16::try_from(x).ok()))
}

fn str_of(v: &OwnedValue) -> Option<String> {
    <&str>::try_from(v).ok().map(str::to_string)
}

struct MessageAccess {
    mas: Arc<Mas>,
}

#[interface(name = "org.bluez.obex.MessageAccess1")]
impl MessageAccess {
    async fn set_folder(&self, name: String) -> Result<(), Error> {
        let current = self.mas.folder.lock().unwrap().clone();
        let target = walk(&current, &name)?;
        let steps = target.clone();
        exchange(&self.mas.client, move |c| {
            Box::pin(async move {
                c.setpath(Some(""), false).await?;
                for s in &steps {
                    c.setpath(Some(s), false).await?;
                }
                Ok(())
            })
        })
        .await?;
        *self.mas.folder.lock().unwrap() = target;
        Ok(())
    }

    async fn list_folders(&self, filters: HashMap<String, OwnedValue>) -> Result<Vec<HashMap<String, OwnedValue>>, Error> {
        let mut params = Vec::new();
        if let Some(n) = filters.get("Offset").and_then(u16_of) {
            params.push((tag::LIST_START_OFFSET, n.to_be_bytes().to_vec()));
        }
        let max = filters.get("MaxCount").and_then(u16_of).unwrap_or(1024);
        params.push((tag::MAX_LIST_COUNT, max.to_be_bytes().to_vec()));
        let body = exchange(&self.mas.client, move |c| {
            Box::pin(async move {
                let headers = vec![Header::Type("x-obex/folder-listing".into()), app_params(&params)];
                c.get(headers).await.map(|(b, _)| b)
            })
        })
        .await?;
        let doc = String::from_utf8_lossy(&body);
        Ok(xml::elements(&doc, "folder")
            .into_iter()
            .filter_map(|a| a.get("name").map(|n| HashMap::from([("Name".to_string(), owned(n))])))
            .collect())
    }

    fn list_filter_fields(&self) -> Vec<String> {
        FILTER_FIELDS.iter().map(|s| s.to_string()).collect()
    }

    async fn list_messages(
        &self,
        folder: String,
        filters: HashMap<String, OwnedValue>,
    ) -> Result<Vec<(OwnedObjectPath, HashMap<String, OwnedValue>)>, Error> {
        let mut params = Vec::new();
        let max = filters.get("MaxCount").and_then(u16_of).unwrap_or(1024);
        params.push((tag::MAX_LIST_COUNT, max.to_be_bytes().to_vec()));
        if let Some(n) = filters.get("Offset").and_then(u16_of) {
            params.push((tag::LIST_START_OFFSET, n.to_be_bytes().to_vec()));
        }
        let subject = filters.get("SubjectLength").and_then(|v| u8::try_from(v).ok()).unwrap_or(255);
        params.push((tag::SUBJECT_LENGTH, vec![subject.max(1)]));
        params.push((tag::PARAMETER_MASK, 0x0000_FFFFu32.to_be_bytes().to_vec()));
        if let Some(Ok(types)) = filters.get("Types").map(|v| v.try_clone().map(Vec::<String>::try_from)) {
            let types = types.unwrap_or_default();
            // A mask of types to leave out.
            let all = [("sms-gsm", 1u8), ("sms-cdma", 2), ("email", 4), ("mms", 8), ("im", 16)];
            let mask = all.iter().filter(|(n, _)| !types.iter().any(|t| t == n)).fold(0, |m, (_, b)| m | b);
            params.push((tag::FILTER_MESSAGE_TYPE, vec![mask]));
        }
        if let Some(s) = filters.get("PeriodBegin").and_then(str_of) {
            params.push((tag::FILTER_PERIOD_BEGIN, s.into_bytes()));
        }
        if let Some(s) = filters.get("PeriodEnd").and_then(str_of) {
            params.push((tag::FILTER_PERIOD_END, s.into_bytes()));
        }
        if let Some(r) = filters.get("Read").and_then(|v| bool::try_from(v).ok()) {
            params.push((tag::FILTER_READ_STATUS, vec![if r { 2 } else { 1 }]));
        }
        if let Some(s) = filters.get("Recipient").and_then(str_of) {
            params.push((tag::FILTER_RECIPIENT, s.into_bytes()));
        }
        if let Some(s) = filters.get("Sender").and_then(str_of) {
            params.push((tag::FILTER_ORIGINATOR, s.into_bytes()));
        }
        if let Some(p) = filters.get("Priority").and_then(|v| bool::try_from(v).ok()) {
            params.push((tag::FILTER_PRIORITY, vec![if p { 1 } else { 2 }]));
        }
        let name = folder.clone();
        let body = exchange(&self.mas.client, move |c| {
            Box::pin(async move {
                let headers = vec![Header::Name(name), Header::Type("x-bt/MAP-msg-listing".into()), app_params(&params)];
                c.get(headers).await.map(|(b, _)| b)
            })
        })
        .await?;
        let base = self.mas.folder.lock().unwrap().clone();
        let shown = format!("/{}", walk(&base, &folder).unwrap_or(base).join("/").to_lowercase());
        let doc = String::from_utf8_lossy(&body);
        let mut out = Vec::new();
        for a in xml::elements(&doc, "msg") {
            let Some(handle) = a.get("handle") else { continue };
            let props = listing_props(&a, &shown);
            if let Some(path) = self.mas.export(handle, props.clone()).await {
                out.push((path, props));
            }
        }
        Ok(out)
    }

    async fn update_inbox(&self) -> Result<(), Error> {
        exchange(&self.mas.client, |c| {
            Box::pin(async move { c.put_object(vec![Header::Type("x-bt/MAP-messageUpdate".into())], FILLER).await.map(|_| ()) })
        })
        .await
    }

    async fn push_message(&self, sourcefile: String, folder: String, args: HashMap<String, OwnedValue>) -> Result<(OwnedObjectPath, HashMap<String, OwnedValue>), Error> {
        let data = std::fs::read(&sourcefile).map_err(|e| Error::InvalidArguments(format!("{sourcefile}: {e}")))?;
        let mut params = vec![(tag::CHARSET, vec![UTF8])];
        if let Some(b) = args.get("Transparent").and_then(|v| bool::try_from(v).ok()) {
            params.push((tag::TRANSPARENT, vec![u8::from(b)]));
        }
        if let Some(b) = args.get("Retry").and_then(|v| bool::try_from(v).ok()) {
            params.push((tag::RETRY, vec![u8::from(b)]));
        }
        if let Some(c) = args.get("Charset").and_then(str_of) {
            if c.eq_ignore_ascii_case("native") {
                params[0] = (tag::CHARSET, vec![0]);
            }
        }
        let addr = self.mas.addr.clone();
        transfer(
            &self.mas.sh,
            &self.mas.session,
            self.mas.client.clone(),
            "",
            "",
            Box::new(move |c| {
                Box::pin(async move {
                    let headers = vec![Header::Name(folder), Header::Type("x-bt/message".into()), app_params(&params)];
                    let got = c.put_object(headers, &data).await?;
                    if let Some(Header::Name(h)) = got.iter().find(|h| matches!(h, Header::Name(_))) {
                        log::info!("{addr}: message pushed as {h}");
                    }
                    Ok(Vec::new())
                })
            }),
        )
        .await
    }
}

struct Message {
    mas: Arc<Mas>,
    handle: String,
    props: HashMap<String, OwnedValue>,
}

impl Message {
    fn s(&self, k: &str) -> String {
        self.props.get(k).and_then(|v| <&str>::try_from(v).ok()).unwrap_or("").to_string()
    }
    fn b(&self, k: &str) -> bool {
        self.props.get(k).and_then(|v| bool::try_from(v).ok()).unwrap_or(false)
    }
    fn n(&self, k: &str) -> u64 {
        self.props.get(k).and_then(|v| u64::try_from(v).ok()).unwrap_or(0)
    }
}

#[interface(name = "org.bluez.obex.Message1")]
impl Message {
    async fn get(&self, targetfile: String, attachment: bool) -> Result<(OwnedObjectPath, HashMap<String, OwnedValue>), Error> {
        let handle = self.handle.clone();
        transfer(
            &self.mas.sh,
            &self.mas.session,
            self.mas.client.clone(),
            &self.handle,
            &targetfile,
            Box::new(move |c| Box::pin(async move { c.get(get_headers(handle, attachment)).await.map(|(b, _)| b) })),
        )
        .await
    }

    #[zbus(property)]
    fn folder(&self) -> String {
        self.s("Folder")
    }
    #[zbus(property)]
    fn subject(&self) -> String {
        self.s("Subject")
    }
    #[zbus(property)]
    fn timestamp(&self) -> String {
        self.s("Timestamp")
    }
    #[zbus(property)]
    fn sender(&self) -> String {
        self.s("Sender")
    }
    #[zbus(property)]
    fn sender_address(&self) -> String {
        self.s("SenderAddress")
    }
    #[zbus(property)]
    fn reply_to(&self) -> String {
        self.s("ReplyTo")
    }
    #[zbus(property)]
    fn recipient(&self) -> String {
        self.s("Recipient")
    }
    #[zbus(property)]
    fn recipient_address(&self) -> String {
        self.s("RecipientAddress")
    }
    #[zbus(property, name = "Type")]
    fn kind(&self) -> String {
        self.s("Type")
    }
    #[zbus(property)]
    fn size(&self) -> u64 {
        self.n("Size")
    }
    #[zbus(property)]
    fn attachment_size(&self) -> u64 {
        self.n("AttachmentSize")
    }
    #[zbus(property)]
    fn text(&self) -> bool {
        self.b("Text")
    }
    #[zbus(property)]
    fn status(&self) -> String {
        self.s("Status")
    }
    #[zbus(property)]
    fn priority(&self) -> bool {
        self.b("Priority")
    }
    #[zbus(property)]
    fn sent(&self) -> bool {
        self.b("Sent")
    }
    #[zbus(property)]
    fn protected(&self) -> bool {
        self.b("Protected")
    }
    #[zbus(property)]
    fn read(&self) -> bool {
        self.b("Read")
    }
    #[zbus(property)]
    async fn set_read(&mut self, read: bool) -> Result<(), zbus::fdo::Error> {
        self.mas.set_status(&self.handle, 0, read).await.map_err(|e| zbus::fdo::Error::Failed(format!("{e:?}")))?;
        self.props.insert("Read".into(), OwnedValue::from(read));
        Ok(())
    }
    #[zbus(property)]
    fn deleted(&self) -> bool {
        self.b("Deleted")
    }
    #[zbus(property)]
    async fn set_deleted(&mut self, deleted: bool) -> Result<(), zbus::fdo::Error> {
        self.mas.set_status(&self.handle, 1, deleted).await.map_err(|e| zbus::fdo::Error::Failed(format!("{e:?}")))?;
        self.props.insert("Deleted".into(), OwnedValue::from(deleted));
        Ok(())
    }
}

// --- Notification server (MNS) -------------------------------------------

/// One phone's MNS connection: event reports until it disconnects.
pub async fn serve_mns(sh: Arc<Shared>, sock: Socket) {
    let addr = sock.addr.clone();
    let stream = match sock.into_stream() {
        Ok(s) => s,
        Err(e) => return log::warn!("MNS connection from {addr}: {e}"),
    };
    log::info!("{addr}: MNS connected");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let dispatch = {
        let (sh, addr) = (sh.clone(), addr.clone());
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                let session = sh.mas.lock().unwrap().values().find(|m| m.addr.eq_ignore_ascii_case(&addr)).cloned();
                match session {
                    Some(m) => m.event(&ev).await,
                    None => log::info!("{addr}: MAP event without a session: {ev:?}"),
                }
            }
        })
    };
    if let Err(e) = mns_loop(stream, tx).await {
        log::info!("{addr}: MNS: {e}");
    }
    let _ = dispatch.await;
    log::info!("{addr}: MNS closed");
}

/// Serves one MNS connection; each reported event goes to `events`.
async fn mns_loop<S: AsyncRead + AsyncWrite + Unpin>(
    mut s: S,
    events: tokio::sync::mpsc::UnboundedSender<HashMap<String, String>>,
) -> std::io::Result<()> {
    let mut body = Vec::new();
    loop {
        let Some(req) = read_request(&mut s).await? else { return Ok(()) };
        let reply = |code, connect, headers| Packet { code, connect, headers };
        match req.code {
            op::CONNECT => {
                let ours = proto::uuid_bytes(MNS_TARGET);
                let ok = req.headers.iter().any(|h| matches!(h, Header::Target(t) if *t == ours));
                let p = if ok {
                    reply(
                        rsp::SUCCESS,
                        Some((0x10, 0, proto::MAX_PACKET)),
                        vec![Header::ConnectionId(1), Header::Who(ours)],
                    )
                } else {
                    reply(rsp::NOT_ACCEPTABLE, Some((0x10, 0, proto::MAX_PACKET)), vec![])
                };
                write_packet(&mut s, &p).await?;
            }
            op::DISCONNECT => {
                write_packet(&mut s, &reply(rsp::SUCCESS, None, vec![])).await?;
                return Ok(());
            }
            op::PUT | op::PUT_FINAL => {
                for h in &req.headers {
                    if let Header::Body(d) | Header::EndOfBody(d) = h {
                        body.extend(d);
                    }
                }
                if req.code == op::PUT {
                    write_packet(&mut s, &reply(rsp::CONTINUE, None, vec![])).await?;
                    continue;
                }
                write_packet(&mut s, &reply(rsp::SUCCESS, None, vec![])).await?;
                let doc = String::from_utf8_lossy(&std::mem::take(&mut body)).into_owned();
                for ev in xml::elements(&doc, "event") {
                    let _ = events.send(ev);
                }
            }
            op::ABORT => {
                body.clear();
                write_packet(&mut s, &reply(rsp::SUCCESS, None, vec![])).await?;
            }
            _ => write_packet(&mut s, &reply(rsp::NOT_IMPLEMENTED, None, vec![])).await?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bmessage() {
        let data = b"BEGIN:BMSG\r\nVERSION:1.0\r\nSTATUS:UNREAD\r\nTYPE:SMS_GSM\r\nFOLDER:TELECOM/MSG/INBOX\r\n\
BEGIN:VCARD\r\nVERSION:2.1\r\nN:Doe;Jane\r\nTEL:+4915112345678\r\nEND:VCARD\r\n\
BEGIN:BENV\r\nBEGIN:VCARD\r\nVERSION:2.1\r\nN:Me\r\nTEL:+49170\r\nEND:VCARD\r\n\
BEGIN:BBODY\r\nCHARSET:UTF-8\r\nLENGTH:40\r\nBEGIN:MSG\r\nHallo,\r\nbis gleich!\r\nEND:MSG\r\nEND:BBODY\r\nEND:BENV\r\nEND:BMSG\r\n";
        let m = parse_bmessage(data);
        assert_eq!(m.name, "Jane Doe");
        assert_eq!(m.number, "+4915112345678");
        assert_eq!(m.text, "Hallo,\nbis gleich!");
    }

    #[test]
    fn folders() {
        let root: Vec<String> = vec![];
        let t = walk(&root, "telecom/msg").unwrap();
        assert_eq!(t, ["telecom", "msg"]);
        assert_eq!(walk(&t, "inbox").unwrap(), ["telecom", "msg", "inbox"]);
        assert_eq!(walk(&t, "..").unwrap(), ["telecom"]);
        assert_eq!(walk(&t, "/").unwrap(), Vec::<String>::new());
        assert!(walk(&root, "..").is_err());
    }

    #[test]
    fn listing_entry() {
        let doc = r#"<MAP-msg-listing version="1.0"><msg handle="0400000000000001" subject="Hi" datetime="20261206T101500" sender_name="Jane" sender_addressing="+4915112345678" type="SMS_GSM" size="2" text="yes" reception_status="complete" read="no" sent="no" protected="no" priority="no"/></MAP-msg-listing>"#;
        let a = &xml::elements(doc, "msg")[0];
        let p = listing_props(a, "/telecom/msg/inbox");
        assert_eq!(<&str>::try_from(&p["Type"]).unwrap(), "sms-gsm");
        assert!(!bool::try_from(&p["Read"]).unwrap());
        assert_eq!(u64::try_from(&p["Size"]).unwrap(), 2);
        assert!(path_safe("0400000000000001"));
        assert!(!path_safe("../x"));
    }

    /// The MNS server answers CONNECT with Who, takes an event report in
    /// two packets, and passes its event on.
    #[tokio::test]
    async fn mns_connect_and_event() {
        let (mut phone, ours) = tokio::io::duplex(4096);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(mns_loop(ours, tx));
        let mut c = proto::Client::connect_with(&mut phone, false, vec![Header::Target(proto::uuid_bytes(MNS_TARGET))])
            .await
            .unwrap();
        let ev = br#"<MAP-event-report version="1.0"><event type="NewMessage" handle="1" folder="TELECOM/MSG/INBOX" msg_type="SMS_GSM"/></MAP-event-report>"#;
        c.put_object(vec![Header::Type("x-bt/MAP-event-report".into())], ev).await.unwrap();
        let got = rx.recv().await.unwrap();
        assert_eq!(got["type"], "NewMessage");
        assert_eq!(got["folder"], "TELECOM/MSG/INBOX");
        c.disconnect().await;
        server.await.unwrap().unwrap();
    }

    /// Another service's Target is refused.
    #[tokio::test]
    async fn mns_refuses_other_targets() {
        let (mut phone, ours) = tokio::io::duplex(4096);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(mns_loop(ours, tx));
        let r = proto::Client::connect_with(&mut phone, false, vec![Header::Target(proto::uuid_bytes(MAS_TARGET))]).await;
        assert!(matches!(r, Err(proto::PushError::Refused(rsp::NOT_ACCEPTABLE))));
    }
}
