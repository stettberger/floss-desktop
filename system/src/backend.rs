//! What the shim needs from a Bluetooth stack.
//!
//! The BlueZ-facing objects only talk to this trait. `floss.rs` implements it
//! on top of Floss' D-Bus API; tests use a mock. Events from the stack flow
//! the other way as [`Event`]s over a channel and are applied to the object
//! tree by `tree.rs`.

use crate::address::Address;
use crate::error::Result;
use std::future::Future;
use std::pin::Pin;

/// Boxed future, so that `Backend` can be used as `Arc<dyn Backend>`.
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AdapterInfo {
    pub hci: i32,
    pub address: Option<Address>,
    pub name: String,
    pub class: u32,
    pub powered: bool,
    pub discoverable: bool,
    pub discoverable_timeout: u32,
    pub pairable: bool,
    pub discovering: bool,
    pub uuids: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AddressType {
    #[default]
    Public,
    Random,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeviceInfo {
    pub address: Address,
    pub address_type: AddressType,
    pub name: Option<String>,
    pub alias: Option<String>,
    pub class: Option<u32>,
    pub appearance: Option<u16>,
    pub icon: Option<String>,
    pub paired: bool,
    pub bonded: bool,
    pub trusted: bool,
    pub blocked: bool,
    pub connected: bool,
    pub rssi: Option<i16>,
    pub tx_power: Option<i16>,
    pub uuids: Vec<String>,
    pub battery_percentage: Option<u8>,
    pub device_type: DeviceType,
}

impl DeviceInfo {
    pub fn new(address: Address) -> Self {
        DeviceInfo { address, ..Default::default() }
    }
}

/// Pairing requests from the stack that must be answered by a BlueZ agent.
#[derive(Clone, Debug, PartialEq)]
pub enum PairingRequest {
    /// Numeric comparison: show the passkey, ask yes/no.
    Confirm { passkey: u32 },
    /// Just-works / consent.
    Consent,
    /// The remote shows a passkey which the user must type in.
    EnterPasskey,
    /// We must display this passkey for the user to type on the remote.
    DisplayPasskey { passkey: u32 },
    /// Legacy PIN code.
    EnterPin,
    DisplayPin { pin: String },
}

/// What kind of device Floss thinks it is (`BtDeviceType`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeviceType {
    #[default]
    Unknown,
    Bredr,
    Le,
    Dual,
}

// ---------------------------------------------------------------------------
// GATT

/// A remote (client side) or local (server side) GATT database entry.
/// Handles are attribute handles: a service's start handle, a
/// characteristic's *value* handle (as in Floss/Android), a descriptor's
/// handle.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GattDescriptor {
    pub uuid: String,
    pub handle: u16,
    pub permissions: u32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GattCharacteristic {
    pub uuid: String,
    pub handle: u16,
    /// GATT characteristic properties (Core Vol 3 Part G 3.3.1.1).
    pub properties: u8,
    pub permissions: u32,
    pub descriptors: Vec<GattDescriptor>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GattService {
    pub uuid: String,
    pub handle: u16,
    pub primary: bool,
    pub characteristics: Vec<GattCharacteristic>,
    /// Start handles of included services.
    pub includes: Vec<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteKind {
    /// Write Request (with response).
    Request,
    /// Write Command (without response).
    Command,
    /// Prepare + execute (BlueZ' "reliable").
    Reliable,
}

/// Answer of the local GATT server to a remote request (ATT error codes).
pub type AttStatus = u8;

/// A read or write from a remote GATT client to our GATT server.
#[derive(Clone, Debug, PartialEq)]
pub enum ServerRequest {
    Read { handle: u16, offset: u16 },
    Write { handle: u16, offset: u16, value: Vec<u8>, need_response: bool, prepare: bool },
    /// Execute (true) or cancel (false) the prepared writes.
    Execute { execute: bool },
}

// ---------------------------------------------------------------------------
// LE advertising

/// One BlueZ LEAdvertisement1, in the terms Floss' advertising sets need.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Advertisement {
    pub connectable: bool,
    /// LE General Discoverable flag; the stack adds the Flags field.
    pub discoverable: bool,
    /// Raw advertising data (AD structures without Flags), built by the shim.
    pub data: Vec<u8>,
    /// Legacy advertising PDUs (data fits into 31 bytes).
    pub legacy: bool,
    /// Advertising interval in 0.625 ms units.
    pub interval: u32,
    /// dBm, 127 = no preference.
    pub tx_power: i8,
    /// Secondary PHY for extended advertising: 1 = 1M, 2 = 2M, 3 = Coded.
    pub secondary_phy: u8,
}

/// A PAN connection to a device's network access point (Network1).
#[derive(Clone, Debug, PartialEq)]
pub enum PanState {
    Connecting,
    /// Up; frames run over this network interface.
    Connected(String),
    Disconnecting,
    /// Gone or failed; `status` is a Floss BtStatus (0 = closed normally).
    Disconnected { status: u32 },
}

/// An RFCOMM connection the stack handed over, until a profile takes it.
#[derive(Clone, Debug)]
pub struct SocketFd(pub std::sync::Arc<std::sync::Mutex<Option<std::os::fd::OwnedFd>>>);

impl SocketFd {
    pub fn new(fd: std::os::fd::OwnedFd) -> Self {
        SocketFd(std::sync::Arc::new(std::sync::Mutex::new(Some(fd))))
    }
    pub fn take(&self) -> Option<std::os::fd::OwnedFd> {
        self.0.lock().unwrap().take()
    }
}

impl PartialEq for SocketFd {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

/// A listener for a profile registered through ProfileManager1.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Listen {
    /// Service name in the SDP record.
    pub name: String,
    /// Service class UUID, lower case 128-bit.
    pub uuid: String,
    /// RFCOMM channel; the stack picks one if None.
    pub channel: Option<u16>,
    /// Ask for authentication and encryption.
    pub secure: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    AdapterAdded(AdapterInfo),
    AdapterRemoved { hci: i32 },
    AdapterChanged(AdapterInfo),
    DeviceFound { hci: i32, device: DeviceInfo },
    DeviceChanged { hci: i32, device: DeviceInfo },
    DeviceRemoved { hci: i32, address: Address },
    PairingRequest { hci: i32, address: Address, request: PairingRequest },
    /// Bonding finished; `status` is a Floss BtStatus (0 = success).
    BondFinished { hci: i32, address: Address, status: u32 },
    /// An outgoing connection failed; `status` is a Floss BtStatus.
    ConnectionFailed { hci: i32, address: Address, status: u32 },

    /// Our GATT client's link to a device came up or went down; `status` is
    /// a GattStatus (0 = success).
    GattConnection { hci: i32, address: Address, connected: bool, status: u32 },
    /// Service discovery finished (also after a Service Changed).
    GattServices { hci: i32, address: Address, services: Vec<GattService> },
    /// A notification or indication from a remote characteristic.
    GattNotification { hci: i32, address: Address, handle: u16, value: Vec<u8> },
    /// The ATT MTU of the link to a device.
    GattMtu { hci: i32, address: Address, mtu: u16 },

    /// A remote GATT client talks to our GATT server. Answer with
    /// [`Backend::server_respond`] using `request_id`.
    GattServerRequest { hci: i32, address: Address, request_id: i32, request: ServerRequest },
    /// A remote GATT client connected to or left our server.
    GattServerConnection { hci: i32, address: Address, connected: bool },
    GattServerMtu { hci: i32, address: Address, mtu: u16 },

    /// An advertising set ended by itself (timeout) or failed later.
    AdvertisingStopped { hci: i32, id: i32 },
    /// PAN state of a device (Floss runs one adapter, so no hci).
    Pan { address: Address, state: PanState },
    /// A line from Floss' hands-free client about a phone (hf.rs).
    Hf { address: Address, event: crate::hf::HfEvent },

    /// A remote device connected to one of our profile listeners.
    SocketIncoming { hci: i32, listener: u64, address: Address, fd: SocketFd },
}

pub enum PairingReply {
    Confirm(bool),
    Passkey(u32),
    Pin(String),
    Reject,
}

/// Stack operations, all asynchronous. Errors are already BlueZ errors.
///
/// Floss has no per-profile connect (only ConnectAllEnabledProfiles) and no
/// Trusted/Blocked notion; the shim keeps those in its own state. See
/// docs/floss-dbus-api.md.
#[allow(dead_code)]
pub trait Backend: Send + Sync + 'static {
    fn set_powered(&self, hci: i32, on: bool) -> BoxFut<'_, ()>;
    fn set_alias(&self, hci: i32, name: &str) -> BoxFut<'_, ()>;
    fn set_discoverable(&self, hci: i32, on: bool, timeout: u32)
        -> BoxFut<'_, ()>;
    fn start_discovery(&self, hci: i32) -> BoxFut<'_, ()>;
    fn stop_discovery(&self, hci: i32) -> BoxFut<'_, ()>;
    /// Whether the stack may accept pairing that the remote starts (BlueZ'
    /// Pairable).
    fn set_accept_incoming(&self, hci: i32, on: bool) -> BoxFut<'_, ()>;

    fn pair(&self, hci: i32, addr: Address) -> BoxFut<'_, ()>;
    fn cancel_pairing(&self, hci: i32, addr: Address) -> BoxFut<'_, ()>;
    fn remove_device(&self, hci: i32, addr: Address) -> BoxFut<'_, ()>;
    fn connect(&self, hci: i32, addr: Address) -> BoxFut<'_, ()>;
    fn disconnect(&self, hci: i32, addr: Address) -> BoxFut<'_, ()>;
    fn set_device_alias(&self, hci: i32, addr: Address, alias: &str)
        -> BoxFut<'_, ()>;

    fn reply_pairing(&self, hci: i32, addr: Address, request: &PairingRequest, reply: PairingReply)
        -> BoxFut<'_, ()>;

    // GATT client. Every operation waits for its result from the stack.
    // The backend serializes operations per device.

    /// Opens our GATT client's LE link to the device (`direct`), or attaches
    /// to an existing link without keeping it up (`!direct`). The result
    /// comes as [`Event::GattConnection`], then [`Event::GattServices`].
    fn gatt_connect(&self, hci: i32, addr: Address, direct: bool) -> BoxFut<'_, ()>;
    fn gatt_disconnect(&self, hci: i32, addr: Address) -> BoxFut<'_, ()>;
    fn gatt_read(&self, hci: i32, addr: Address, handle: u16, descriptor: bool) -> BoxFut<'_, Vec<u8>>;
    fn gatt_write(&self, hci: i32, addr: Address, handle: u16, value: Vec<u8>, kind: WriteKind)
        -> BoxFut<'_, ()>;
    fn gatt_write_descriptor(&self, hci: i32, addr: Address, handle: u16, value: Vec<u8>) -> BoxFut<'_, ()>;
    /// Registers (or drops) notifications for a characteristic value
    /// handle in the stack; the CCCD write is the caller's.
    fn gatt_register_notify(&self, hci: i32, addr: Address, handle: u16, enable: bool) -> BoxFut<'_, ()>;

    // GATT server: one per adapter, shared by all BlueZ applications.

    /// Adds a service; returns it with the handles the stack assigned.
    fn server_add_service(&self, hci: i32, service: GattService) -> BoxFut<'_, GattService>;
    fn server_remove_service(&self, hci: i32, handle: u16) -> BoxFut<'_, ()>;
    fn server_respond(&self, hci: i32, addr: Address, request_id: i32, status: AttStatus, offset: u16,
        value: Vec<u8>) -> BoxFut<'_, ()>;
    fn server_notify(&self, hci: i32, addr: Address, handle: u16, confirm: bool, value: Vec<u8>)
        -> BoxFut<'_, ()>;

    // LE advertising

    /// Starts an advertising set; returns its id.
    fn start_advertising(&self, hci: i32, adv: Advertisement) -> BoxFut<'_, i32>;
    fn stop_advertising(&self, hci: i32, id: i32) -> BoxFut<'_, ()>;
    /// PAN as the user of the device's network access point; the result
    /// comes as [`Event::Pan`].
    fn pan_connect(&self, addr: Address) -> BoxFut<'_, ()>;
    fn pan_disconnect(&self, addr: Address) -> BoxFut<'_, ()>;
    /// A command line for Floss' hands-free client (hf.rs), such as
    /// `dial ADDR NUMBER`; results come as [`Event::Hf`].
    fn hf_command(&self, line: String) -> BoxFut<'_, ()>;

    // RFCOMM for ProfileManager1. A listener publishes an SDP record and
    // accepts until closed; connections arrive as Event::SocketIncoming.

    fn socket_listen(&self, hci: i32, listen: Listen) -> BoxFut<'_, u64>;
    fn socket_close(&self, hci: i32, listener: u64) -> BoxFut<'_, ()>;
    /// Connects to the service `uuid` on `addr` (the stack looks up the
    /// channel through SDP).
    fn socket_connect(&self, hci: i32, addr: Address, uuid: String) -> BoxFut<'_, std::os::fd::OwnedFd>;
}
