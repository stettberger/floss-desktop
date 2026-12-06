//! `org.bluez.Error.*` as returned to BlueZ clients.

use zbus::DBusError;

#[derive(Debug, DBusError)]
#[zbus(prefix = "org.bluez.Error")]
#[allow(dead_code)]
pub enum BluezError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Failed(String),
    InvalidArguments(String),
    InvalidState(String),
    InProgress(String),
    NotReady(String),
    NotSupported(String),
    NotAuthorized(String),
    NotPermitted(String),
    NotAvailable(String),
    NotConnected(String),
    AlreadyConnected(String),
    AlreadyExists(String),
    DoesNotExist(String),
    AuthenticationFailed(String),
    AuthenticationCanceled(String),
    AuthenticationRejected(String),
    AuthenticationTimeout(String),
    ConnectionAttemptFailed(String),
    Rejected(String),
    Canceled(String),
}

pub type Result<T> = std::result::Result<T, BluezError>;

/// Maps a Floss `BtStatus` code to the closest BlueZ error.
///
/// Values follow `BtStatus` in floss/rust/topshim/src/btif.rs:323
/// (android-17.0.0_r2).
pub fn from_bt_status(status: u32, what: &str) -> BluezError {
    let msg = format!("{what}: Floss status {status}");
    match status {
        1 => BluezError::Failed(msg),              // Fail
        2 => BluezError::NotReady(msg),            // NotReady
        3 => BluezError::Failed(msg),              // NoMemory
        4 => BluezError::InProgress(msg),          // Busy
        5 => BluezError::AlreadyExists(msg),       // Done
        6 => BluezError::NotSupported(msg),        // Unsupported
        7 => BluezError::InvalidArguments(msg),    // InvalidParam
        8 => BluezError::Failed(msg),              // Unhandled
        9 => BluezError::AuthenticationFailed(msg), // AuthFailure
        10 => BluezError::DoesNotExist(msg),       // RemoteDeviceDown
        11 => BluezError::AuthenticationRejected(msg), // AuthRejected
        15 => BluezError::AuthenticationTimeout(msg), // Timeout
        16 => BluezError::DoesNotExist(msg),       // DeviceNotFound
        17 => BluezError::NotReady(msg),           // UnexpectedState
        _ => BluezError::Failed(msg),
    }
}
