//! Bluetooth addresses and BlueZ object paths.
//!
//! BlueZ names adapters `/org/bluez/hciN` and devices
//! `/org/bluez/hciN/dev_AA_BB_CC_DD_EE_FF`. Floss identifies adapters by a
//! (virtual) HCI index and devices by their address string `AA:BB:CC:DD:EE:FF`.

use std::fmt;
use std::str::FromStr;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Default)]
pub struct Address(pub [u8; 6]);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("invalid Bluetooth address: {0:?}")]
pub struct InvalidAddress(pub String);

impl FromStr for Address {
    type Err = InvalidAddress;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = || InvalidAddress(s.to_string());
        let mut out = [0u8; 6];
        let mut parts = s.split(|c| c == ':' || c == '_');
        for byte in out.iter_mut() {
            let p = parts.next().ok_or_else(err)?;
            if p.len() != 2 {
                return Err(err());
            }
            *byte = u8::from_str_radix(p, 16).map_err(|_| err())?;
        }
        if parts.next().is_some() {
            return Err(err());
        }
        Ok(Address(out))
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let a = self.0;
        write!(f, "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}", a[0], a[1], a[2], a[3], a[4], a[5])
    }
}

impl Address {
    /// Path component used by BlueZ, e.g. `dev_AA_BB_CC_DD_EE_FF`.
    pub fn path_component(&self) -> String {
        format!("dev_{}", self.to_string().replace(':', "_"))
    }
}

pub fn adapter_path(hci: i32) -> String {
    format!("/org/bluez/hci{hci}")
}

pub fn device_path(hci: i32, addr: &Address) -> String {
    format!("{}/{}", adapter_path(hci), addr.path_component())
}

/// Splits a BlueZ device path into adapter index and address.
pub fn parse_device_path(path: &str) -> Option<(i32, Address)> {
    let rest = path.strip_prefix("/org/bluez/hci")?;
    let (hci, dev) = rest.split_once('/')?;
    let hci = hci.parse().ok()?;
    let addr = dev.strip_prefix("dev_")?.parse().ok()?;
    Some((hci, addr))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let a: Address = "00:1a:7D:da:71:13".parse().unwrap();
        assert_eq!(a.to_string(), "00:1A:7D:DA:71:13");
        let p = device_path(0, &a);
        assert_eq!(p, "/org/bluez/hci0/dev_00_1A_7D_DA_71_13");
        assert_eq!(parse_device_path(&p), Some((0, a)));
    }

    #[test]
    fn rejects_garbage() {
        assert!("00:11:22:33:44".parse::<Address>().is_err());
        assert!("00:11:22:33:44:55:66".parse::<Address>().is_err());
        assert!("zz:11:22:33:44:55".parse::<Address>().is_err());
        assert_eq!(parse_device_path("/org/bluez/hci0"), None);
    }
}
