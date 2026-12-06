//! floss-desktop-system: owns `org.bluez` on the system bus and serves the BlueZ
//! API (Adapter1, Device1, AgentManager1, Battery1, Network1, ObjectManager,
//! GATT client and server, LE advertising) on top of Floss.
//!
//! Environment: `FLOSS_SHIM_BUS=session` uses the session bus (for tests),
//! `FLOSS_PAN_SOCKET` overrides Floss' PAN socket (see pan.rs), `RUST_LOG`
//! controls logging.

mod address;
mod advertising;
mod backend;
mod error;
mod floss;
mod floss_gatt;
mod floss_socket;
mod gatt;
mod gatt_server;
mod hf;
mod icon;
mod pan;
mod profile;
mod telephony;
mod tree;

#[cfg(test)]
mod tests;

use log::{error, info};
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};
use tree::{Shared, State};
use zbus::fdo::RequestNameFlags;

#[tokio::main]
async fn main() -> anyhow_lite::Result {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let conn = match std::env::var("FLOSS_SHIM_BUS").as_deref() {
        Ok("session") => zbus::Connection::session().await?,
        _ => zbus::Connection::system().await?,
    };

    let floss = floss::Floss::new(conn.clone()).await?;
    // systemd's StateDirectory= sets $STATE_DIRECTORY.
    let state_dir = std::env::var_os("STATE_DIRECTORY")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| "/var/lib/floss-desktop-system".into());
    let mut state = State::load(state_dir.join("devices"));
    state.default_alias = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .unwrap_or_default();
    let ctx = Arc::new(Shared { conn: conn.clone(), backend: floss.clone(), state: Mutex::new(state) });
    tree::export_root(&ctx).await?;

    // Take the name only once the root objects exist, so clients that start
    // talking to org.bluez right away find them.
    conn.request_name_with_flags("org.bluez", RequestNameFlags::DoNotQueue.into()).await?;
    info!("serving org.bluez on top of Floss");

    let (tx, mut rx) = mpsc::unbounded_channel();
    // If talking to Floss fails (btmanagerd gone, callback refused), exit and
    // let systemd restart us rather than serving a tree that never updates.
    let runner = tokio::spawn(async move {
        match floss.run(tx).await {
            Ok(()) => error!("lost the connection to Floss"),
            Err(e) => error!("talking to Floss: {e}"),
        }
        std::process::exit(1);
    });

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            ev = rx.recv() => match ev {
                Some(ev) => if let Err(e) = tree::handle_event(&ctx, ev).await {
                    error!("applying event: {e}");
                },
                None => break,
            },
            _ = tokio::signal::ctrl_c() => break,
            _ = term.recv() => break,
        }
    }
    runner.abort();
    tree::release_agents(&ctx).await;
    profile::release_all(&ctx).await;
    Ok(())
}

/// Minimal error plumbing for main without pulling in anyhow.
mod anyhow_lite {
    pub type Result = std::result::Result<(), Box<dyn std::error::Error + Send + Sync>>;
}
