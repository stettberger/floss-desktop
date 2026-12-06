//! The hands-free side of phone calls through Floss' HF client socket.
//!
//! nix/patches/floss-hf-client.patch serves Floss' HFP hands-free role on
//! a Unix socket. It accepts several clients: floss-desktop-user uses it
//! for call audio and notifications, and the shim reads the same lines for
//! org.bluez.Telephony1 (telephony.rs). The lines are described in the
//! patch (floss_hf_client.cc); this module turns them into
//! [`Event::Hf`] and sends commands.
//!
//! The patch announces `current_calls_end` after a call list but never
//! sends it (Floss reports no end of AT+CLCC). The reader therefore treats
//! a call list as complete once no `current_call` line came for
//! [`LIST_QUIET`].

use crate::address::Address;
use crate::backend::Event;
use crate::error::{BluezError, Result};
use log::{debug, info, warn};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::UnixStream;
use tokio::sync::{mpsc, Mutex};
use tokio::time::Instant;

pub const DEFAULT_SOCKET: &str = "/var/run/bluetooth/audio/.hf_client";
/// The phone answers AT+CLCC with one line per call, back to back.
const LIST_QUIET: Duration = Duration::from_millis(300);

/// One call as the phone lists it (+CLCC).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CurrentCall {
    pub index: u32,
    pub incoming: bool,
    /// bthf_client_call_state_t
    pub state: u32,
    pub multiparty: bool,
    pub number: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HfEvent {
    /// bthf_client_connection_state_t, peer features, CHLD features.
    Connection { state: u32, peer_feat: u32, chld_feat: u32 },
    Battery(u8),
    Signal(u8),
    Service(bool),
    Roaming(bool),
    Call(u32),
    CallSetup(u32),
    CallHeld(u32),
    Inband(bool),
    Clip(String),
    Waiting(String),
    Operator(String),
    /// A complete answer to `query_calls`.
    Calls(Vec<CurrentCall>),
    /// bthf_client_cmd_complete_t (0 = OK) and the CME error.
    Result { kind: u32, cme: u32 },
}

pub enum Line {
    Event(Address, HfEvent),
    CurrentCall(Address, CurrentCall),
}

/// Parses one line from the socket; None for lines the shim ignores.
pub fn parse_line(line: &str) -> Option<Line> {
    let mut f = line.splitn(3, ' ');
    let kind = f.next()?;
    let addr: Address = f.next()?.parse().ok()?;
    let rest = f.next().unwrap_or("");
    let nums: Vec<u32> = rest.split(' ').map_while(|s| s.parse().ok()).collect();
    let n = |i: usize| nums.get(i).copied();
    let ev = match kind {
        "connection" => HfEvent::Connection { state: n(0)?, peer_feat: n(1).unwrap_or(0), chld_feat: n(2).unwrap_or(0) },
        "battery" => HfEvent::Battery(n(0)?.min(5) as u8),
        "signal" => HfEvent::Signal(n(0)?.min(5) as u8),
        "network" => HfEvent::Service(n(0)? != 0),
        "roaming" => HfEvent::Roaming(n(0)? != 0),
        "call" => HfEvent::Call(n(0)?),
        "callsetup" => HfEvent::CallSetup(n(0)?),
        "callheld" => HfEvent::CallHeld(n(0)?),
        "inband" => HfEvent::Inband(n(0)? != 0),
        "clip" => HfEvent::Clip(rest.to_string()),
        "waiting" => HfEvent::Waiting(rest.to_string()),
        "operator" => HfEvent::Operator(rest.to_string()),
        "result" => HfEvent::Result { kind: n(0)?, cme: n(1).unwrap_or(0) },
        "current_call" => {
            let number = rest.splitn(5, ' ').nth(4).unwrap_or("").to_string();
            return Some(Line::CurrentCall(
                addr,
                CurrentCall { index: n(0)?, incoming: n(1)? == 1, state: n(2)?, multiparty: n(3)? == 1, number },
            ));
        }
        _ => return None,
    };
    Some(Line::Event(addr, ev))
}

pub struct Hf {
    path: String,
    writer: Mutex<Option<OwnedWriteHalf>>,
}

impl Hf {
    pub fn new() -> Self {
        let path = std::env::var("FLOSS_HF_SOCKET").unwrap_or_else(|_| DEFAULT_SOCKET.into());
        Hf { path, writer: Mutex::new(None) }
    }

    pub async fn send(&self, line: String) -> Result<()> {
        let mut w = self.writer.lock().await;
        let Some(stream) = w.as_mut() else {
            return Err(BluezError::NotReady("Floss offers no hands-free (adapter off, or Floss without floss-hf-client.patch)".into()));
        };
        debug!("HF: > {line}");
        if let Err(e) = stream.write_all(format!("{line}\n").as_bytes()).await {
            *w = None;
            return Err(BluezError::Failed(format!("HF socket: {e}")));
        }
        Ok(())
    }

    /// Talks to the socket for as long as the shim runs.
    pub async fn run(&self, events: mpsc::UnboundedSender<Event>) {
        let mut announced = false;
        loop {
            let stream = match UnixStream::connect(&self.path).await {
                Ok(s) => s,
                Err(e) => {
                    if !announced {
                        debug!("HF socket {}: {e} (retrying)", self.path);
                        announced = true;
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            announced = false;
            info!("HF: connected to Floss at {}", self.path);
            let (r, w) = stream.into_split();
            *self.writer.lock().await = Some(w);
            let mut lines = BufReader::new(r).lines();
            // Phones that are not disconnected.
            let mut active = BTreeSet::new();
            // Call lists being received, and when they count as complete.
            let mut lists: BTreeMap<Address, BTreeMap<u32, CurrentCall>> = BTreeMap::new();
            let mut deadline: Option<Instant> = None;
            loop {
                let next = tokio::select! {
                    l = lines.next_line() => l,
                    _ = sleep_until(deadline) => {
                        deadline = None;
                        for (address, calls) in std::mem::take(&mut lists) {
                            let event = HfEvent::Calls(calls.into_values().collect());
                            let _ = events.send(Event::Hf { address, event });
                        }
                        continue;
                    }
                };
                match next {
                    Ok(Some(line)) => {
                        debug!("HF: < {line}");
                        match parse_line(&line) {
                            Some(Line::CurrentCall(addr, call)) => {
                                lists.entry(addr).or_default().insert(call.index, call);
                                deadline = Some(Instant::now() + LIST_QUIET);
                            }
                            Some(Line::Event(address, event)) => {
                                if let HfEvent::Connection { state, .. } = event {
                                    if state == 0 {
                                        active.remove(&address);
                                    } else {
                                        active.insert(address);
                                    }
                                }
                                let _ = events.send(Event::Hf { address, event });
                            }
                            None => {}
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        warn!("HF socket: {e}");
                        break;
                    }
                }
            }
            info!("HF: Floss went away");
            *self.writer.lock().await = None;
            for address in active {
                let event = HfEvent::Connection { state: 0, peer_feat: 0, chld_feat: 0 };
                let _ = events.send(Event::Hf { address, event });
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(l: &str) -> HfEvent {
        match parse_line(l) {
            Some(Line::Event(_, e)) => e,
            _ => panic!("{l}"),
        }
    }

    #[test]
    fn lines() {
        assert_eq!(
            ev("connection 00:11:22:33:44:55 3 233 127"),
            HfEvent::Connection { state: 3, peer_feat: 233, chld_feat: 127 }
        );
        assert_eq!(ev("battery 00:11:22:33:44:55 4"), HfEvent::Battery(4));
        assert_eq!(ev("network 00:11:22:33:44:55 1"), HfEvent::Service(true));
        assert_eq!(ev("operator 00:11:22:33:44:55 Tele Kom"), HfEvent::Operator("Tele Kom".into()));
        assert_eq!(ev("clip 00:11:22:33:44:55 +49151"), HfEvent::Clip("+49151".into()));
        assert_eq!(ev("result 00:11:22:33:44:55 7 30"), HfEvent::Result { kind: 7, cme: 30 });
        let Some(Line::CurrentCall(_, c)) = parse_line("current_call 00:11:22:33:44:55 2 1 4 0 +49 151") else {
            panic!()
        };
        assert_eq!(c, CurrentCall { index: 2, incoming: true, state: 4, multiparty: false, number: "+49 151".into() });
        let Some(Line::CurrentCall(_, c)) = parse_line("current_call 00:11:22:33:44:55 1 0 2 0") else { panic!() };
        assert_eq!(c.number, "");
        assert!(parse_line("hello 1").is_none());
        assert!(parse_line("volume 00:11:22:33:44:55 speaker 7").is_none());
        assert!(parse_line("ring 00:11:22:33:44:55").is_none());
    }
}
