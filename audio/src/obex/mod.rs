//! File transfer: Object Push (OPP) over Floss' RFCOMM sockets, offered to
//! the desktop as obexd's `org.bluez.obex`.

#[allow(dead_code)] // the full code tables, not all used
pub mod proto;
mod service;
mod sockets;

pub use service::run;

type Res<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
