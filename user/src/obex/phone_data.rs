//! The phone's contacts and messages on the desktop, without an app
//! asking for them: when a phone connects (its hands-free link, from
//! `hf`), we
//!
//! - pull its phonebook once (PBAP, names and numbers only), so that the
//!   notification of an incoming call shows the caller's name;
//! - open a message access session (MAP) with notifications, so that new
//!   messages show up as desktop notifications.
//!
//! Both are ordinary obexd sessions (other programs see them under
//! `/org/bluez/obex/client`). A phone takes one connection per message
//! service, so CreateSession for MAP hands out the session kept here. Android asks once on the phone whether the
//! computer may read contacts and messages. FLOSS_DESKTOP_USER_PHONE_DATA=off
//! turns this off.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::mpsc;

use super::proto::{app_params, Header};
use super::service::{self, exchange, Kind, Shared};

/// vCard properties we ask for: FN, N, TEL (PropertySelector bits).
const NAMES_AND_NUMBERS: u64 = (1 << 1) | (1 << 2) | (1 << 7);
/// Time for the phone to finish its own setup after the hands-free link.
const SETTLE: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum LinkEvent {
    Connected(String),
    Disconnected(String),
}

/// Names by phone number, from every phone's phonebook.
#[derive(Default)]
pub struct Contacts {
    by_number: RwLock<HashMap<String, String>>,
}

/// Compares numbers by their last nine digits: "+49 151 1234567" and
/// "01511234567" are the same number.
fn number_key(n: &str) -> Option<String> {
    let digits: String = n.chars().filter(char::is_ascii_digit).collect();
    if digits.len() < 5 {
        return None;
    }
    Some(digits[digits.len().saturating_sub(9)..].to_string())
}

impl Contacts {
    pub fn name_for(&self, number: &str) -> Option<String> {
        self.by_number.read().unwrap().get(&number_key(number)?).cloned()
    }

    fn add(&self, entries: Vec<(String, Vec<String>)>) -> usize {
        let mut m = self.by_number.write().unwrap();
        let mut n = 0;
        for (name, numbers) in entries {
            for num in numbers {
                if let Some(k) = number_key(&num) {
                    m.insert(k, name.clone());
                    n += 1;
                }
            }
        }
        n
    }
}

/// The hands-free side's handle: reports phones coming and going, looks
/// up callers.
#[derive(Clone)]
pub struct Link {
    tx: mpsc::UnboundedSender<LinkEvent>,
    contacts: Arc<Contacts>,
}

impl Link {
    pub fn connected(&self, addr: &str) {
        let _ = self.tx.send(LinkEvent::Connected(addr.to_uppercase()));
    }
    pub fn disconnected(&self, addr: &str) {
        let _ = self.tx.send(LinkEvent::Disconnected(addr.to_uppercase()));
    }
    pub fn name_for(&self, number: &str) -> Option<String> {
        self.contacts.name_for(number)
    }
}

pub struct LinkRx {
    pub(super) rx: mpsc::UnboundedReceiver<LinkEvent>,
    contacts: Arc<Contacts>,
    /// Per phone: its MAP session, and the task setting it up.
    phones: Arc<Mutex<HashMap<String, Phone>>>,
}

#[derive(Default)]
struct Phone {
    map_session: Option<String>,
    setup: Option<tokio::task::AbortHandle>,
}

pub fn link() -> (Link, LinkRx) {
    let (tx, rx) = mpsc::unbounded_channel();
    let contacts = Arc::new(Contacts::default());
    (Link { tx, contacts: contacts.clone() }, LinkRx { rx, contacts, phones: Arc::default() })
}

fn enabled() -> bool {
    !std::env::var("FLOSS_DESKTOP_USER_PHONE_DATA").is_ok_and(|v| matches!(v.to_lowercase().as_str(), "0" | "off" | "no"))
}

impl LinkRx {
    pub(super) async fn handle(&self, sh: &Arc<Shared>, ev: LinkEvent) {
        if !enabled() {
            return;
        }
        match ev {
            LinkEvent::Connected(addr) => {
                if self.phones.lock().unwrap().get(&addr).is_some_and(|p| p.setup.is_some() || p.map_session.is_some()) {
                    return;
                }
                let (sh, contacts, phones, a) = (sh.clone(), self.contacts.clone(), self.phones.clone(), addr.clone());
                let task = tokio::spawn(async move { setup(sh, a, contacts, phones).await });
                self.phones.lock().unwrap().entry(addr).or_default().setup = Some(task.abort_handle());
            }
            LinkEvent::Disconnected(addr) => {
                let Some(p) = self.phones.lock().unwrap().remove(&addr) else { return };
                if let Some(t) = p.setup {
                    t.abort();
                }
                if let Some(path) = p.map_session {
                    sh.kept.lock().unwrap().remove(&path);
                    let _ = service::remove_session(sh, &path).await;
                }
            }
        }
    }
}

async fn setup(sh: Arc<Shared>, addr: String, contacts: Arc<Contacts>, phones: Arc<Mutex<HashMap<String, Phone>>>) {
    tokio::time::sleep(SETTLE).await;
    match pull_contacts(&sh, &addr).await {
        Ok(entries) => {
            let n = contacts.add(entries);
            log::info!("{addr}: {n} phone numbers from the phonebook");
        }
        Err(e) => log::info!("{addr}: no phonebook ({e})"),
    }
    match service::create_session(&sh, &addr, Kind::Map, String::new()).await {
        Ok(path) => {
            log::info!("{addr}: messages through {}", path.as_str());
            sh.kept.lock().unwrap().insert(path.as_str().to_string());
            let mut p = phones.lock().unwrap();
            let e = p.entry(addr).or_default();
            e.map_session = Some(path.as_str().to_string());
            e.setup = None;
        }
        Err(e) => {
            log::info!("{addr}: no message access ({e:?})");
            if let Some(p) = phones.lock().unwrap().get_mut(&addr) {
                p.setup = None;
            }
        }
    }
}

/// The main phonebook, names and numbers.
async fn pull_contacts(sh: &Arc<Shared>, addr: &str) -> Result<Vec<(String, Vec<String>)>, String> {
    let path = service::create_session(sh, addr, Kind::Pbap, String::new()).await.map_err(|e| format!("{e:?}"))?;
    let client = sh.client(path.as_str()).ok_or("session vanished")?;
    let r = exchange(&client, |c| {
        Box::pin(async move {
            c.setpath(Some(""), false).await?;
            c.setpath(Some("telecom"), false).await?;
            c.setpath(Some("pb"), false).await?;
            let headers = vec![
                Header::Name("telecom/pb.vcf".into()),
                Header::Type("x-bt/phonebook".into()),
                app_params(&[(0x07, vec![1]), (0x06, NAMES_AND_NUMBERS.to_be_bytes().to_vec()), (0x04, vec![0xFF, 0xFF])]),
            ];
            c.get(headers).await.map(|(b, _)| b)
        })
    })
    .await;
    let _ = service::remove_session(sh, path.as_str()).await;
    let body = r.map_err(|e| format!("{e:?}"))?;
    Ok(parse_vcards(&String::from_utf8_lossy(&body)))
}

/// (name, numbers) of each vCard.
pub fn parse_vcards(doc: &str) -> Vec<(String, Vec<String>)> {
    // Unfold continuation lines (RFC 2425: a line starting with a space).
    let mut lines: Vec<String> = Vec::new();
    for l in doc.split('\n').map(|l| l.trim_end_matches('\r')) {
        match (l.strip_prefix(' ').or_else(|| l.strip_prefix('\t')), lines.last_mut()) {
            (Some(rest), Some(last)) => last.push_str(rest),
            _ => lines.push(l.to_string()),
        }
    }
    let mut out = Vec::new();
    let (mut fn_, mut n, mut tels) = (String::new(), String::new(), Vec::new());
    for l in &lines {
        let (key, value) = l.split_once(':').unwrap_or((l.as_str(), ""));
        let name = key.split(';').next().unwrap_or("").to_uppercase();
        match name.as_str() {
            "BEGIN" => {
                fn_.clear();
                n.clear();
                tels.clear();
            }
            "FN" => fn_ = value.trim().to_string(),
            "N" => n = value.split(';').filter(|s| !s.is_empty()).rev().collect::<Vec<_>>().join(" "),
            "TEL" if !value.trim().is_empty() => tels.push(value.trim().to_string()),
            "END" => {
                let name = if fn_.is_empty() { n.clone() } else { fn_.clone() };
                if !name.is_empty() && !tels.is_empty() {
                    out.push((name, std::mem::take(&mut tels)));
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vcards() {
        let doc = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jane Doe\r\nN:Doe;Jane;;;\r\nTEL;TYPE=CELL:+49 151 1234567\r\nTEL;TYPE=HOME:0531 123\r\n 456\r\nEND:VCARD\r\n\
BEGIN:VCARD\r\nVERSION:3.0\r\nN:Muster;Max\r\nTEL:0170-9876543\r\nEND:VCARD\r\n\
BEGIN:VCARD\r\nVERSION:3.0\r\nFN:No Number\r\nEND:VCARD\r\n";
        let v = parse_vcards(doc);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0], ("Jane Doe".to_string(), vec!["+49 151 1234567".to_string(), "0531 123456".to_string()]));
        assert_eq!(v[1].0, "Max Muster");
    }

    #[test]
    fn numbers_match_across_formats() {
        let c = Contacts::default();
        c.add(vec![("Jane".into(), vec!["+49 151 1234567".into()])]);
        assert_eq!(c.name_for("01511234567").as_deref(), Some("Jane"));
        assert_eq!(c.name_for("+491511234567").as_deref(), Some("Jane"));
        assert_eq!(c.name_for("01511234568"), None);
        assert_eq!(c.name_for("112"), None);
    }
}
