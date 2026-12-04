//! freedesktop icon names from the Class of Device, like BlueZ' class_to_icon().

pub fn from_class(class: u32) -> &'static str {
    let major = (class >> 8) & 0x1f;
    let minor = (class >> 2) & 0x3f;
    match major {
        0x01 => "computer",
        0x02 => match minor {
            0x01 | 0x02 | 0x03 | 0x05 => "phone",
            0x04 => "modem",
            _ => "phone",
        },
        0x03 => "network-wireless",
        0x04 => match minor {
            0x01 | 0x02 => "audio-headset",
            0x06 => "audio-headphones",
            0x0b | 0x0c | 0x0d => "camera-video",
            _ => "audio-card",
        },
        0x05 => match (minor & 0x30) >> 4 {
            0x01 => "input-keyboard",
            0x02 => "input-mouse",
            0x03 => "input-keyboard",
            _ => match minor & 0x0f {
                0x01 | 0x02 => "input-gaming",
                0x05 => "input-tablet",
                _ => "input-keyboard",
            },
        },
        0x06 => {
            if minor & 0x20 != 0 {
                "printer"
            } else if minor & 0x08 != 0 {
                "camera-photo"
            } else {
                "video-display"
            }
        }
        0x07 => "watch",
        _ => "bluetooth",
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn known_classes() {
        assert_eq!(super::from_class(0x240404), "audio-headset");
        assert_eq!(super::from_class(0x002580), "input-mouse");
        assert_eq!(super::from_class(0x5a020c), "phone");
        assert_eq!(super::from_class(0), "bluetooth");
    }
}
