//! ANSI E1.20 RDM message encoding and the parameter IDs the emulator uses.

use crate::acn::{be16, be32};
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Uid {
    pub manu: u16,
    pub device: u32,
}

impl Uid {
    pub const BROADCAST: Uid = Uid {
        manu: 0xFFFF,
        device: 0xFFFF_FFFF,
    };
    pub const ALL_CONTROLLERS: Uid = Uid {
        manu: 0xFFFC,
        device: 0xFFFF_FFFF,
    };
    pub const ALL_DEVICES: Uid = Uid {
        manu: 0xFFFD,
        device: 0xFFFF_FFFF,
    };

    pub fn new(manu: u16, device: u32) -> Self {
        Uid { manu, device }
    }

    /// Read from the first six bytes of `b`.
    pub fn read(b: &[u8]) -> Uid {
        Uid {
            manu: be16(b),
            device: be32(&b[2..]),
        }
    }

    pub fn bytes(&self) -> [u8; 6] {
        let mut b = [0; 6];
        b[..2].copy_from_slice(&self.manu.to_be_bytes());
        b[2..].copy_from_slice(&self.device.to_be_bytes());
        b
    }

    /// True if an RDM message addressed to `self` is a broadcast that includes `target`.
    pub fn is_broadcast_for(&self, target: Uid) -> bool {
        self.device == 0xFFFF_FFFF && (self.manu == 0xFFFF || self.manu == target.manu)
    }

    pub fn is_broadcast(&self) -> bool {
        self.device == 0xFFFF_FFFF
    }
}

impl fmt::Display for Uid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04x}:{:08x}", self.manu, self.device)
    }
}

impl FromStr for Uid {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        let err = || format!("expected a UID like 7ff0:00000001, got '{s}'");
        let (m, d) = s.split_once(':').ok_or_else(err)?;
        Ok(Uid {
            manu: u16::from_str_radix(m, 16).map_err(|_| err())?,
            device: u32::from_str_radix(d, 16).map_err(|_| err())?,
        })
    }
}

pub const GET: u8 = 0x20;
pub const SET: u8 = 0x30;

pub const ACK: u8 = 0x00;
pub const NACK: u8 = 0x02;
pub const ACK_OVERFLOW: u8 = 0x03;

/// Parameter data per response. A multiple of 2 and 6 so lists split cleanly.
pub const RESPONSE_CHUNK: usize = 228;

#[derive(Debug, Clone, PartialEq)]
pub struct RdmMessage {
    pub dest: Uid,
    pub src: Uid,
    pub transaction: u8,
    /// Port ID in commands, response type in responses.
    pub port_or_type: u8,
    pub message_count: u8,
    pub sub_device: u16,
    pub command_class: u8,
    pub pid: u16,
    pub data: Vec<u8>,
}

impl RdmMessage {
    pub fn command(dest: Uid, src: Uid, cc: u8, pid: u16, data: &[u8]) -> Self {
        RdmMessage {
            dest,
            src,
            transaction: 0,
            port_or_type: 1,
            message_count: 0,
            sub_device: 0,
            command_class: cc,
            pid,
            data: data.to_vec(),
        }
    }

    /// Build the response to `self` as sent by `responder`.
    pub fn reply(&self, responder: Uid, response_type: u8, data: &[u8]) -> Self {
        RdmMessage {
            dest: self.src,
            src: responder,
            transaction: self.transaction,
            port_or_type: response_type,
            message_count: 0,
            sub_device: self.sub_device,
            command_class: self.command_class + 1,
            pid: self.pid,
            data: data.to_vec(),
        }
    }

    /// Parse a message starting at the 0xCC start code.
    pub fn parse(b: &[u8]) -> Option<RdmMessage> {
        if b.len() < 26 || b[0] != 0xCC || b[1] != 0x01 {
            return None;
        }
        let len = b[2] as usize;
        let pdl = b[23] as usize;
        if len != 24 + pdl || b.len() < len + 2 || checksum(&b[..len]) != be16(&b[len..]) {
            return None;
        }
        Some(RdmMessage {
            dest: Uid::read(&b[3..]),
            src: Uid::read(&b[9..]),
            transaction: b[15],
            port_or_type: b[16],
            message_count: b[17],
            sub_device: be16(&b[18..]),
            command_class: b[20],
            pid: be16(&b[21..]),
            data: b[24..len].to_vec(),
        })
    }

    pub fn pack(&self) -> Vec<u8> {
        debug_assert!(self.data.len() <= 231);
        let mut b = vec![0xCC, 0x01, (24 + self.data.len()) as u8];
        b.extend(self.dest.bytes());
        b.extend(self.src.bytes());
        b.extend([self.transaction, self.port_or_type, self.message_count]);
        b.extend(self.sub_device.to_be_bytes());
        b.push(self.command_class);
        b.extend(self.pid.to_be_bytes());
        b.push(self.data.len() as u8);
        b.extend(&self.data);
        let sum = checksum(&b);
        b.extend(sum.to_be_bytes());
        b
    }
}

fn checksum(b: &[u8]) -> u16 {
    b.iter().fold(0u16, |s, &v| s.wrapping_add(v as u16))
}

pub mod nr {
    pub const UNKNOWN_PID: u16 = 0x0000;
    pub const FORMAT_ERROR: u16 = 0x0001;
    pub const UNSUPPORTED_COMMAND_CLASS: u16 = 0x0005;
    pub const DATA_OUT_OF_RANGE: u16 = 0x0006;
    pub const SUB_DEVICE_OUT_OF_RANGE: u16 = 0x0009;
    pub const ENDPOINT_NUMBER_INVALID: u16 = 0x000C;
    pub const UNKNOWN_UID: u16 = 0x000E;
    pub const UNKNOWN_SCOPE: u16 = 0x000F;
    pub const INVALID_STATIC_CONFIG_TYPE: u16 = 0x0010;
}

macro_rules! pids {
    ($($name:ident = $value:literal,)*) => {
        pub mod pid {
            $(pub const $name: u16 = $value;)*
        }
        pub fn pid_name(p: u16) -> String {
            match p {
                $($value => stringify!($name).to_string(),)*
                _ => format!("PID 0x{p:04x}"),
            }
        }
    };
}

pids! {
    STATUS_MESSAGES = 0x0030,
    STATUS_ID_DESCRIPTION = 0x0031,
    CLEAR_STATUS_ID = 0x0032,
    SUPPORTED_PARAMETERS = 0x0050,
    DEVICE_INFO = 0x0060,
    PRODUCT_DETAIL_ID_LIST = 0x0070,
    DEVICE_MODEL_DESCRIPTION = 0x0080,
    MANUFACTURER_LABEL = 0x0081,
    DEVICE_LABEL = 0x0082,
    FACTORY_DEFAULTS = 0x0090,
    SOFTWARE_VERSION_LABEL = 0x00C0,
    DMX_PERSONALITY = 0x00E0,
    DMX_PERSONALITY_DESCRIPTION = 0x00E1,
    DMX_START_ADDRESS = 0x00F0,
    SLOT_INFO = 0x0120,
    SLOT_DESCRIPTION = 0x0121,
    SENSOR_DEFINITION = 0x0200,
    SENSOR_VALUE = 0x0201,
    DEVICE_HOURS = 0x0400,
    LIST_INTERFACES = 0x0700,
    INTERFACE_LABEL = 0x0701,
    INTERFACE_HARDWARE_ADDRESS = 0x0702,
    IPV4_CURRENT_ADDRESS = 0x0705,
    COMPONENT_SCOPE = 0x0800,
    SEARCH_DOMAIN = 0x0801,
    TCP_COMMS_STATUS = 0x0802,
    ENDPOINT_LIST = 0x0900,
    ENDPOINT_LIST_CHANGE = 0x0901,
    IDENTIFY_ENDPOINT = 0x0902,
    ENDPOINT_TO_UNIVERSE = 0x0903,
    ENDPOINT_MODE = 0x0904,
    ENDPOINT_LABEL = 0x0905,
    ENDPOINT_RESPONDERS = 0x090B,
    ENDPOINT_RESPONDER_LIST_CHANGE = 0x090C,
    BINDING_CONTROL_FIELDS = 0x090D,
    IDENTIFY_DEVICE = 0x1000,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_checksum() {
        let m = RdmMessage::command(
            Uid::new(0x7FF0, 1),
            Uid::new(0x6574, 2),
            SET,
            0x00F0,
            &[0, 5],
        );
        let mut bytes = m.pack();
        assert_eq!(bytes.len(), 28);
        assert_eq!(RdmMessage::parse(&bytes), Some(m));
        *bytes.last_mut().unwrap() ^= 1;
        assert_eq!(RdmMessage::parse(&bytes), None);
    }
}
