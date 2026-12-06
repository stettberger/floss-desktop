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
    /// PAN state of a device (Floss runs one adapter, so no hci).
    Pan { address: Address, state: PanState },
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

    /// PAN as the user of the device's network access point; the result
    /// comes as [`Event::Pan`].
    fn pan_connect(&self, addr: Address) -> BoxFut<'_, ()>;
    fn pan_disconnect(&self, addr: Address) -> BoxFut<'_, ()>;
}
