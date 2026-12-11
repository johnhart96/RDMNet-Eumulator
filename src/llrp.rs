//! LLRP target (E1.33 section 5): lets a controller find and configure the node by
//! multicast, with no broker.

use crate::acn::{self, Cid, ROOT_LLRP, be16, be32};
use crate::node::Node;
use crate::rdm::{RdmMessage, Uid};
use crate::{lock, log, net, node::Outcome};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const PORT: u16 = 5569;
pub const REQUEST_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 250, 133);
pub const RESPONSE_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 250, 134);
pub const BROADCAST_CID: Cid = [
    0xfb, 0xad, 0x82, 0x2c, 0xbd, 0x0c, 0x4d, 0x4c, 0xbd, 0xc8, 0x7e, 0xab, 0xeb, 0xc8, 0x5a, 0xff,
];

pub const PROBE_REQUEST: u32 = 1;
pub const PROBE_REPLY: u32 = 2;
pub const RDM_CMD: u32 = 3;

const FILTER_CLIENT_CONN_INACTIVE: u16 = 0x0001;
const FILTER_BROKERS_ONLY: u16 = 0x0002;
const COMPONENT_RPT_DEVICE: u8 = 0;
const MAX_BACKOFF_MS: u32 = 1500;

pub struct Packet {
    pub sender: Cid,
    pub destination: Cid,
    pub transaction: u32,
    pub vector: u32,
    pub data: Vec<u8>,
}

pub fn parse(bytes: &[u8]) -> Option<Packet> {
    let root = acn::parse_udp(bytes)?;
    if root.vector != ROOT_LLRP {
        return None;
    }
    let (body, _) = acn::split_pdu(&root.data)?;
    if body.len() < 24 {
        return None;
    }
    Some(Packet {
        sender: root.cid,
        vector: be32(body),
        destination: body[4..20].try_into().ok()?,
        transaction: be32(&body[20..]),
        data: body[24..].to_vec(),
    })
}

/// Pack an LLRP message; `inner` is the complete nested PDU.
pub fn pack(
    sender: &Cid,
    destination: &Cid,
    transaction: u32,
    vector: u32,
    inner: &[u8],
) -> Vec<u8> {
    let llrp = acn::pdu(&[
        &vector.to_be_bytes(),
        destination,
        &transaction.to_be_bytes(),
        inner,
    ]);
    acn::udp_message(ROOT_LLRP, sender, &llrp)
}

/// Whether a Probe Request is asking for this node.
fn probe_matches(data: &[u8], uid: Uid, connected: bool) -> bool {
    let Some((body, _)) = acn::split_pdu(data) else {
        return false;
    };
    // vector, lower UID, upper UID, filter, then known UIDs
    if body.len() < 15 || body[0] != 0x01 {
        return false;
    }
    let key = |u: Uid| ((u.manu as u64) << 32) | u.device as u64;
    let (lower, upper) = (Uid::read(&body[1..]), Uid::read(&body[7..]));
    let filter = be16(&body[13..]);
    key(uid) >= key(lower)
        && key(uid) <= key(upper)
        && filter & FILTER_BROKERS_ONLY == 0
        && !(filter & FILTER_CLIENT_CONN_INACTIVE != 0 && connected)
        && !body[15..]
            .as_chunks::<6>()
            .0
            .iter()
            .any(|c| Uid::read(c) == uid)
}

pub struct Reply {
    pub bytes: Vec<u8>,
    /// Probe replies are spread out in time so many targets do not collide.
    pub delayed: bool,
}

/// Work out what, if anything, to send in answer to a datagram.
pub fn handle(node: &mut Node, bytes: &[u8]) -> Vec<Reply> {
    let Some(p) = parse(bytes) else { return vec![] };
    if !node.online || (p.destination != node.cid && p.destination != BROADCAST_CID) {
        return vec![];
    }
    let (cid, uid) = (node.cid, node.uid);
    match p.vector {
        PROBE_REQUEST if probe_matches(&p.data, uid, node.comms.broker.is_some()) => {
            let inner = acn::pdu(&[&[0x01], &uid.bytes(), &node.mac, &[COMPONENT_RPT_DEVICE]]);
            let bytes = pack(&cid, &p.sender, p.transaction, PROBE_REPLY, &inner);
            vec![Reply {
                bytes,
                delayed: true,
            }]
        }
        RDM_CMD => {
            // The RDM Command PDU body is the RDM packet; its start code is the vector.
            let Some(cmd) = acn::split_pdu(&p.data).and_then(|(b, _)| RdmMessage::parse(b)) else {
                return vec![];
            };
            if cmd.dest != uid && !cmd.dest.is_broadcast_for(uid) {
                return vec![];
            }
            let before = node.config_generation;
            let outcome = node.handle_rdm(0, &cmd);
            if node.config_generation != before {
                node.reconfigured_by_llrp = true;
            }
            let Outcome::Response(responses) = outcome else {
                return vec![];
            };
            responses
                .iter()
                .map(|r| {
                    let inner = acn::pdu(&[&r.pack()]);
                    let bytes = pack(&cid, &p.sender, p.transaction, RDM_CMD, &inner);
                    Reply {
                        bytes,
                        delayed: false,
                    }
                })
                .collect()
        }
        _ => vec![],
    }
}

/// Serve LLRP on `interface` until the process exits.
pub fn spawn(node: Arc<Mutex<Node>>, interface: Ipv4Addr) -> std::io::Result<()> {
    let socket = net::multicast_socket(PORT, interface)?;
    socket.join_multicast_v4(&REQUEST_GROUP, &interface)?;
    let target = SocketAddrV4::new(RESPONSE_GROUP, PORT);
    std::thread::spawn(move || {
        let mut buf = [0u8; 2048];
        let mut pending: Vec<(Instant, Vec<u8>)> = Vec::new();
        loop {
            if let Ok((len, from)) = socket.recv_from(&mut buf) {
                for reply in handle(&mut lock(&node), &buf[..len]) {
                    if reply.delayed {
                        let nanos = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map_or(0, |d| d.subsec_nanos());
                        let wait = Duration::from_millis((nanos / 1000 % MAX_BACKOFF_MS) as u64);
                        log!("LLRP probe from {}, replying", from.ip());
                        pending.push((Instant::now() + wait, reply.bytes));
                    } else if let Err(e) = socket.send_to(&reply.bytes, target) {
                        log!("LLRP send failed: {e}");
                    }
                }
            }
            let now = Instant::now();
            pending.retain(|(due, bytes)| {
                if *due > now {
                    return true;
                }
                if let Err(e) = socket.send_to(bytes, target) {
                    log!("LLRP send failed: {e}");
                }
                false
            });
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::NodeConfig;
    use crate::rdm::{GET, pid};

    fn probe(lower: Uid, upper: Uid, filter: u16, known: &[Uid]) -> Vec<u8> {
        let known: Vec<u8> = known.iter().flat_map(|u| u.bytes()).collect();
        let inner = acn::pdu(&[
            &[0x01],
            &lower.bytes(),
            &upper.bytes(),
            &filter.to_be_bytes(),
            &known,
        ]);
        pack(&[9; 16], &BROADCAST_CID, 77, PROBE_REQUEST, &inner)
    }

    #[test]
    fn probe_reply_layout_and_suppression() {
        let mut node = Node::new(NodeConfig::default());
        let all = (Uid::new(0, 0), Uid::BROADCAST);
        let replies = handle(&mut node, &probe(all.0, all.1, 0, &[]));
        assert_eq!(replies.len(), 1);
        // 16 preamble + 23 root + 27 LLRP header + 17 probe reply
        assert_eq!(replies[0].bytes.len(), 83);
        let p = parse(&replies[0].bytes).unwrap();
        assert_eq!(
            (p.vector, p.transaction, p.destination),
            (PROBE_REPLY, 77, [9; 16])
        );

        let suppressed = probe(all.0, all.1, 0, &[node.uid]);
        assert!(handle(&mut node, &suppressed).is_empty());
        assert!(handle(&mut node, &probe(all.0, all.1, FILTER_BROKERS_ONLY, &[])).is_empty());
        assert!(handle(&mut node, &probe(all.0, Uid::new(1, 0), 0, &[])).is_empty());
    }

    #[test]
    fn rdm_over_llrp() {
        let mut node = Node::new(NodeConfig::default());
        let cmd = RdmMessage::command(node.uid, Uid::new(0x6574, 1), GET, pid::DEVICE_LABEL, &[]);
        let bytes = pack(&[9; 16], &node.cid, 5, RDM_CMD, &acn::pdu(&[&cmd.pack()]));
        let replies = handle(&mut node, &bytes);
        assert_eq!(replies.len(), 1);
        let p = parse(&replies[0].bytes).unwrap();
        let r = RdmMessage::parse(acn::split_pdu(&p.data).unwrap().0).unwrap();
        assert_eq!(r.data, node.label.as_bytes());
    }
}
