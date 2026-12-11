//! ACN (E1.17) PDU framing shared by E1.31 and E1.33.

pub const ACN_ID: &[u8; 12] = b"ASC-E1.17\0\0\0";

pub const ROOT_E131_DATA: u32 = 0x04;
pub const ROOT_RPT: u32 = 0x05;
pub const ROOT_E131_EXTENDED: u32 = 0x08;
pub const ROOT_BROKER: u32 = 0x09;
pub const ROOT_LLRP: u32 = 0x0A;

pub type Cid = [u8; 16];

/// Largest TCP PDU block we will buffer.
const MAX_BLOCK: usize = 1 << 20;

/// Wrap `parts` (vector, header, data) in a PDU with a 20-bit length.
pub fn pdu(parts: &[&[u8]]) -> Vec<u8> {
    let len = 3 + parts.iter().map(|p| p.len()).sum::<usize>();
    let mut out = Vec::with_capacity(len);
    out.push(0xF0 | ((len >> 16) as u8 & 0x0F));
    out.push((len >> 8) as u8);
    out.push(len as u8);
    for p in parts {
        out.extend_from_slice(p);
    }
    out
}

/// A PDU with a 12-bit length, the form E1.31 uses.
pub fn short_pdu(parts: &[&[u8]]) -> Vec<u8> {
    let len = 2 + parts.iter().map(|p| p.len()).sum::<usize>();
    debug_assert!(len <= 0x0FFF);
    let mut out = (0x7000 | len as u16).to_be_bytes().to_vec();
    for p in parts {
        out.extend_from_slice(p);
    }
    out
}

/// Split the first PDU off `buf`, returning (contents after flags/length, rest).
pub fn split_pdu(buf: &[u8]) -> Option<(&[u8], &[u8])> {
    let flags = *buf.first()?;
    let (hdr, len) = if flags & 0x80 != 0 {
        let b = buf.get(..3)?;
        (
            3,
            ((b[0] as usize & 0x0F) << 16) | ((b[1] as usize) << 8) | b[2] as usize,
        )
    } else {
        let b = buf.get(..2)?;
        (2, ((b[0] as usize & 0x0F) << 8) | b[1] as usize)
    };
    if len < hdr || len > buf.len() {
        return None;
    }
    Some((&buf[hdr..len], &buf[len..]))
}

#[derive(Debug, Clone, PartialEq)]
pub struct RootPdu {
    pub vector: u32,
    pub cid: Cid,
    pub data: Vec<u8>,
}

impl RootPdu {
    pub fn parse(block: &[u8]) -> Option<(RootPdu, &[u8])> {
        let (body, rest) = split_pdu(block)?;
        if body.len() < 20 {
            return None;
        }
        let pdu = RootPdu {
            vector: be32(body),
            cid: body[4..20].try_into().ok()?,
            data: body[20..].to_vec(),
        };
        Some((pdu, rest))
    }
}

pub fn udp_message(vector: u32, cid: &Cid, data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x00, 0x10, 0x00, 0x00];
    out.extend_from_slice(ACN_ID);
    out.extend(pdu(&[&vector.to_be_bytes(), cid, data]));
    out
}

pub fn parse_udp(packet: &[u8]) -> Option<RootPdu> {
    if packet.len() < 16 || packet[..4] != [0x00, 0x10, 0x00, 0x00] || &packet[4..16] != ACN_ID {
        return None;
    }
    RootPdu::parse(&packet[16..]).map(|(p, _)| p)
}

pub fn tcp_message(vector: u32, cid: &Cid, data: &[u8]) -> Vec<u8> {
    let root = pdu(&[&vector.to_be_bytes(), cid, data]);
    let mut out = ACN_ID.to_vec();
    out.extend_from_slice(&(root.len() as u32).to_be_bytes());
    out.extend(root);
    out
}

/// Reassembles E1.33 TCP messages from an arbitrary byte stream.
#[derive(Default)]
pub struct TcpFramer {
    buf: Vec<u8>,
}

impl TcpFramer {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// All complete root PDUs received so far. `Err` means the stream is corrupt.
    pub fn drain(&mut self) -> Result<Vec<RootPdu>, &'static str> {
        let mut out = Vec::new();
        while self.buf.len() >= 16 {
            if &self.buf[..12] != ACN_ID {
                return Err("bad ACN preamble");
            }
            let len = be32(&self.buf[12..]) as usize;
            if len > MAX_BLOCK {
                return Err("PDU block too large");
            }
            if self.buf.len() < 16 + len {
                break;
            }
            let mut block = &self.buf[16..16 + len];
            while !block.is_empty() {
                let (p, rest) = RootPdu::parse(block).ok_or("bad root layer PDU")?;
                out.push(p);
                block = rest;
            }
            self.buf.drain(..16 + len);
        }
        Ok(out)
    }
}

/// Big-endian readers. Callers must have checked the length.
pub fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

pub fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

/// NUL-padded fixed-width string field.
pub fn padded(s: &str, width: usize) -> Vec<u8> {
    let mut v = s.as_bytes().to_vec();
    v.truncate(width - 1);
    v.resize(width, 0);
    v
}

pub fn unpadded(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framer_handles_fragments_and_back_to_back_messages() {
        let cid = [7; 16];
        let mut stream = tcp_message(ROOT_BROKER, &cid, &[1, 2, 3]);
        stream.extend(tcp_message(ROOT_RPT, &cid, &[4]));
        let mut f = TcpFramer::default();
        let mut got = Vec::new();
        for chunk in stream.chunks(5) {
            f.push(chunk);
            got.extend(f.drain().unwrap());
        }
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].data, [1, 2, 3]);
        assert_eq!(got[1].vector, ROOT_RPT);
    }

    #[test]
    fn garbage_is_rejected() {
        let mut f = TcpFramer::default();
        f.push(&[0; 32]);
        assert!(f.drain().is_err());
        assert!(split_pdu(&[0xF0, 0xFF, 0xFF]).is_none());
        assert!(parse_udp(&[0; 10]).is_none());
    }
}
