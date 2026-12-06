//! OBEX with phones over Floss' RFCOMM and L2CAP sockets, offered to the
//! desktop as obexd's `org.bluez.obex`: file transfer (OPP), the phone's
//! contacts and call history (PBAP) and its messages (MAP).

#[allow(dead_code)] // the full code tables, not all used
pub mod proto;
mod map;
mod pbap;
mod phone_data;
mod service;
mod sockets;
mod xml;

pub use phone_data::{link, Link};
pub use service::run;

type Res<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
