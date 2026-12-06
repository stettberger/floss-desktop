//! PAN user (internet over a phone) through Floss' PAN socket.
//!
//! Floss' Rust layer does not offer PAN. nix/patches/floss-pan.patch makes
//! btadapterd enable the PAN user role itself and serve it on a Unix socket
//! (root only): we send `connect ADDR` / `disconnect ADDR` and get
//! `connection ADDR STATE STATUS LOCAL_ROLE REMOTE_ROLE IFNAME` lines. While
//! a connection is up, Floss bridges it to the TAP interface IFNAME
//! (`bt-pan`); configuring it (DHCP) is NetworkManager's job, as with
//! bluetoothd's `bnep0`.
//!
//! The socket exists while btadapterd runs; [`Pan::run`] reconnects when it
//! comes back and reports every connection as gone when it goes away.

use crate::address::Address;
use crate::backend::{Event, PanState};
use crate::error::{BluezError, Result};
use log::{debug, info, warn};
use std::collections::BTreeSet;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::UnixStream;
use tokio::sync::{mpsc, Mutex};

pub const DEFAULT_SOCKET: &str = "/var/run/bluetooth/pan";

/// btpan_connection_state_t (include/hardware/bt_pan.h).
const CONNECTED: u32 = 0;
const CONNECTING: u32 = 1;
const DISCONNECTED: u32 = 2;
const DISCONNECTING: u32 = 3;

pub struct Pan {
    path: String,
    writer: Mutex<Option<OwnedWriteHalf>>,
}

/// Parses one line from Floss' PAN socket.
pub fn parse_line(line: &str) -> Option<(Address, PanState)> {
    let f: Vec<&str> = line.split(' ').collect();
    if f.len() != 7 || f[0] != "connection" {
        return None;
    }
    let addr: Address = f[1].parse().ok()?;
    let state: u32 = f[2].parse().ok()?;
    let status: u32 = f[3].parse().ok()?;
    let ifname = f[6];
    Some((
        addr,
        match state {
            CONNECTED if status == 0 && ifname != "-" => PanState::Connected(ifname.to_string()),
            // Connected without a usable interface: Floss closes it again.
            CONNECTED => PanState::Disconnected { status: status.max(1) },
            CONNECTING => PanState::Connecting,
            DISCONNECTING => PanState::Disconnecting,
            DISCONNECTED => PanState::Disconnected { status },
            _ => return None,
        },
    ))
}

impl Pan {
    pub fn new() -> Self {
        let path = std::env::var("FLOSS_PAN_SOCKET").unwrap_or_else(|_| DEFAULT_SOCKET.into());
        Pan { path, writer: Mutex::new(None) }
    }

    async fn send(&self, line: String) -> Result<()> {
        let mut w = self.writer.lock().await;
        let Some(stream) = w.as_mut() else {
            return Err(BluezError::NotReady("Floss offers no PAN (adapter off, or Floss without floss-pan.patch)".into()));
        };
        if let Err(e) = stream.write_all(format!("{line}\n").as_bytes()).await {
            *w = None;
            return Err(BluezError::Failed(format!("PAN socket: {e}")));
        }
        Ok(())
    }

    pub async fn connect(&self, addr: Address) -> Result<()> {
        self.send(format!("connect {addr}")).await
    }

    pub async fn disconnect(&self, addr: Address) -> Result<()> {
        self.send(format!("disconnect {addr}")).await
    }

    /// Talks to the socket for as long as the shim runs.
    pub async fn run(&self, events: mpsc::UnboundedSender<Event>) {
        let mut announced = false;
        loop {
            let stream = match UnixStream::connect(&self.path).await {
                Ok(s) => s,
                Err(e) => {
                    if !announced {
                        debug!("PAN socket {}: {e} (retrying)", self.path);
                        announced = true;
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            announced = false;
            info!("PAN: connected to Floss at {}", self.path);
            let (r, w) = stream.into_split();
            *self.writer.lock().await = Some(w);
            let mut lines = BufReader::new(r).lines();
            // Peers Floss told us about that are not disconnected.
            let mut active = BTreeSet::new();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        debug!("PAN: {line}");
                        if line.starts_with("hello ") {
                            continue;
                        }
                        let Some((addr, state)) = parse_line(&line) else {
                            warn!("PAN: cannot parse {line:?}");
                            continue;
                        };
                        if matches!(state, PanState::Disconnected { .. }) {
                            active.remove(&addr);
                        } else {
                            active.insert(addr);
                        }
                        let _ = events.send(Event::Pan { address: addr, state });
                    }
                    Ok(None) => break,
                    Err(e) => {
                        warn!("PAN socket: {e}");
                        break;
                    }
                }
            }
            info!("PAN: Floss went away");
            *self.writer.lock().await = None;
            for addr in active {
                let _ = events.send(Event::Pan { address: addr, state: PanState::Disconnected { status: 0 } });
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines() {
        let a: Address = "F0:F0:F0:F0:F0:0A".parse().unwrap();
        assert_eq!(parse_line("connection F0:F0:F0:F0:F0:0A 0 0 2 1 bt-pan"), Some((a, PanState::Connected("bt-pan".into()))));
        assert_eq!(parse_line("connection F0:F0:F0:F0:F0:0A 1 0 2 1 bt-pan"), Some((a, PanState::Connecting)));
        assert_eq!(parse_line("connection F0:F0:F0:F0:F0:0A 2 1 2 1 bt-pan"), Some((a, PanState::Disconnected { status: 1 })));
        assert_eq!(parse_line("connection F0:F0:F0:F0:F0:0A 0 18 2 1 bt-pan"), Some((a, PanState::Disconnected { status: 18 })));
        assert_eq!(parse_line("connection F0:F0:F0:F0:F0:0A 0 0 2 1 -"), Some((a, PanState::Disconnected { status: 1 })));
        assert_eq!(parse_line("connection F0:F0:F0:F0:F0:0A 3 0 2 1 bt-pan"), Some((a, PanState::Disconnecting)));
        assert_eq!(parse_line("hello 1"), None);
        assert_eq!(parse_line("connection nonsense 0 0 2 1 bt-pan"), None);
    }
}
