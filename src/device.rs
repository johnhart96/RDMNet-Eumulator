//! The RDMnet Device client: finds a broker, connects, and answers RPT requests.

use crate::acn::{self, Cid, ROOT_BROKER, ROOT_RPT, RootPdu, TcpFramer, be16, be32, padded};
use crate::discovery;
use crate::node::{Node, Outcome};
use crate::rdm::{self, RdmMessage, Uid};
use crate::{lock, log};
use mdns_sd::ServiceDaemon;
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(45);
const RETRY: Duration = Duration::from_secs(3);

pub mod broker_vector {
    pub const CONNECT: u16 = 0x0001;
    pub const CONNECT_REPLY: u16 = 0x0002;
    pub const REDIRECT_V4: u16 = 0x0004;
    pub const FETCH_CLIENT_LIST: u16 = 0x0006;
    pub const CONNECTED_CLIENT_LIST: u16 = 0x0007;
    pub const CLIENT_ADD: u16 = 0x0008;
    pub const CLIENT_REMOVE: u16 = 0x0009;
    pub const DISCONNECT: u16 = 0x000E;
    pub const NULL: u16 = 0x000F;
}

pub mod rpt_vector {
    pub const REQUEST: u32 = 1;
    pub const STATUS: u32 = 2;
    pub const NOTIFICATION: u32 = 3;
}

pub mod rpt_status {
    pub const UNKNOWN_RPT_UID: u16 = 0x0001;
    pub const UNKNOWN_RDM_UID: u16 = 0x0004;
    pub const UNKNOWN_ENDPOINT: u16 = 0x0005;
    pub const BROADCAST_COMPLETE: u16 = 0x0006;
    pub const UNKNOWN_VECTOR: u16 = 0x0007;
    pub const INVALID_MESSAGE: u16 = 0x0008;
    pub const INVALID_COMMAND_CLASS: u16 = 0x0009;
}

pub const CLIENT_PROTOCOL_RPT: u32 = 5;
pub const CLIENT_TYPE_DEVICE: u8 = 0;
pub const CLIENT_TYPE_CONTROLLER: u8 = 1;

const DISCONNECT_SHUTDOWN: u16 = 0x0000;
const DISCONNECT_RPT_RECONFIGURE: u16 = 0x0006;
const DISCONNECT_LLRP_RECONFIGURE: u16 = 0x0007;

pub fn broker_message(cid: &Cid, vector: u16, data: &[u8]) -> Vec<u8> {
    acn::tcp_message(ROOT_BROKER, cid, &acn::pdu(&[&vector.to_be_bytes(), data]))
}

/// Split a broker PDU into its vector and data.
pub fn parse_broker(data: &[u8]) -> Option<(u16, &[u8])> {
    let (body, _) = acn::split_pdu(data)?;
    (body.len() >= 2).then(|| (be16(body), &body[2..]))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClientEntry {
    pub cid: Cid,
    pub uid: Uid,
    pub client_type: u8,
}

impl ClientEntry {
    pub fn pack(&self) -> Vec<u8> {
        acn::pdu(&[
            &CLIENT_PROTOCOL_RPT.to_be_bytes(),
            &self.cid,
            &self.uid.bytes(),
            &[self.client_type],
            &[0; 16], // binding CID
        ])
    }

    pub fn parse(bytes: &[u8]) -> Option<(ClientEntry, &[u8])> {
        let (b, rest) = acn::split_pdu(bytes)?;
        if b.len() < 43 || be32(b) != CLIENT_PROTOCOL_RPT {
            return None;
        }
        let entry = ClientEntry {
            cid: b[4..20].try_into().ok()?,
            uid: Uid::read(&b[20..]),
            client_type: b[26],
        };
        Some((entry, rest))
    }
}

pub fn connect_message(
    entry: &ClientEntry,
    scope: &str,
    search_domain: &str,
    flags: u8,
) -> Vec<u8> {
    let mut d = padded(scope, 63);
    d.extend(1u16.to_be_bytes()); // E1.33 version
    d.extend(padded(search_domain, 231));
    d.push(flags);
    d.extend(entry.pack());
    broker_message(&entry.cid, broker_vector::CONNECT, &d)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RptHeader {
    pub source: Uid,
    pub source_endpoint: u16,
    pub dest: Uid,
    pub dest_endpoint: u16,
    pub sequence: u32,
}

impl RptHeader {
    /// Parse an RPT PDU into (vector, header, nested data).
    pub fn parse(data: &[u8]) -> Option<(u32, RptHeader, &[u8])> {
        let (b, _) = acn::split_pdu(data)?;
        if b.len() < 25 {
            return None;
        }
        let header = RptHeader {
            source: Uid::read(&b[4..]),
            source_endpoint: be16(&b[10..]),
            dest: Uid::read(&b[12..]),
            dest_endpoint: be16(&b[18..]),
            sequence: be32(&b[20..]),
        };
        Some((be32(b), header, &b[25..]))
    }

    pub fn message(&self, cid: &Cid, vector: u32, inner: &[u8]) -> Vec<u8> {
        let rpt = acn::pdu(&[
            &vector.to_be_bytes(),
            &self.source.bytes(),
            &self.source_endpoint.to_be_bytes(),
            &self.dest.bytes(),
            &self.dest_endpoint.to_be_bytes(),
            &self.sequence.to_be_bytes(),
            &[0],
            inner,
        ]);
        acn::tcp_message(ROOT_RPT, cid, &rpt)
    }

    /// The header for a reply travelling back to the sender.
    pub fn reversed(&self, from: Uid) -> RptHeader {
        RptHeader {
            source: from,
            source_endpoint: self.dest_endpoint,
            dest: self.source,
            dest_endpoint: self.source_endpoint,
            sequence: self.sequence,
        }
    }

    pub fn status(&self, cid: &Cid, from: Uid, code: u16) -> Vec<u8> {
        let inner = acn::pdu(&[&code.to_be_bytes()]);
        self.reversed(from).message(cid, rpt_vector::STATUS, &inner)
    }
}

/// An RPT Request or Notification body: a vector and a list of RDM command PDUs.
pub fn rdm_list(messages: &[&RdmMessage]) -> Vec<u8> {
    let list: Vec<u8> = messages
        .iter()
        .flat_map(|m| acn::pdu(&[&m.pack()]))
        .collect();
    acn::pdu(&[&1u32.to_be_bytes(), &list])
}

pub fn parse_rdm_list(data: &[u8]) -> Option<Vec<RdmMessage>> {
    let (body, _) = acn::split_pdu(data)?;
    if body.len() < 4 || be32(body) != 1 {
        return None;
    }
    let mut rest = &body[4..];
    let mut out = Vec::new();
    while !rest.is_empty() {
        let (cmd, next) = acn::split_pdu(rest)?;
        out.push(RdmMessage::parse(cmd)?);
        rest = next;
    }
    Some(out)
}

/// An unsolicited update: sent to every controller when something changes locally.
pub fn update_message(node: &Node, my_uid: Uid, endpoint: u16, update: &RdmMessage) -> Vec<u8> {
    let header = RptHeader {
        source: my_uid,
        source_endpoint: endpoint,
        dest: Uid::ALL_CONTROLLERS,
        dest_endpoint: 0,
        sequence: 0,
    };
    header.message(&node.cid, rpt_vector::NOTIFICATION, &rdm_list(&[update]))
}

/// Process one RPT message from the broker and return the messages to send back.
pub fn handle_rpt(node: &mut Node, my_uid: Uid, root: &RootPdu) -> Vec<Vec<u8>> {
    let Some((vector, header, inner)) = RptHeader::parse(&root.data) else {
        return vec![];
    };
    let for_me = header.dest == my_uid
        || header.dest == Uid::ALL_DEVICES
        || (header.dest.manu == Uid::ALL_DEVICES.manu
            && header.dest.device >> 16 == my_uid.manu as u32);
    if !for_me {
        return vec![];
    }
    let cid = node.cid;
    let status = |code| {
        // A completed broadcast is the one status that is not a failure.
        if code != rpt_status::BROADCAST_COMPLETE {
            log!(
                "RPT request from {} to endpoint {} rejected (status 0x{code:04x})",
                header.source,
                header.dest_endpoint
            );
        }
        vec![header.status(&cid, my_uid, code)]
    };
    match vector {
        rpt_vector::REQUEST => {}
        // Status and notification messages need no answer.
        rpt_vector::STATUS | rpt_vector::NOTIFICATION => return vec![],
        _ => return status(rpt_status::UNKNOWN_VECTOR),
    }
    let Some(cmd) = parse_rdm_list(inner).and_then(|l| l.into_iter().next()) else {
        return status(rpt_status::INVALID_MESSAGE);
    };
    // The default responder may be addressed by the UID the broker gave us.
    let mut local = cmd.clone();
    if header.dest_endpoint == 0 && cmd.dest == my_uid {
        local.dest = node.uid;
    }
    match node.handle_rdm(header.dest_endpoint, &local) {
        Outcome::UnknownEndpoint => status(rpt_status::UNKNOWN_ENDPOINT),
        Outcome::UnknownUid => status(rpt_status::UNKNOWN_RDM_UID),
        Outcome::InvalidCommandClass => status(rpt_status::INVALID_COMMAND_CLASS),
        Outcome::Broadcast => status(rpt_status::BROADCAST_COMPLETE),
        Outcome::Response(mut responses) => {
            // A successful SET is announced to every controller.
            let announce = cmd.command_class == rdm::SET
                && responses.iter().all(|r| r.port_or_type != rdm::NACK);
            for r in &mut responses {
                r.src = cmd.dest;
                if announce {
                    r.dest = Uid::BROADCAST;
                }
            }
            let reply = RptHeader {
                source: my_uid,
                source_endpoint: header.dest_endpoint,
                dest: if announce {
                    Uid::ALL_CONTROLLERS
                } else {
                    header.source
                },
                dest_endpoint: 0,
                sequence: header.sequence,
            };
            // The notification carries the original command, then the response(s).
            let mut list = vec![&cmd];
            list.extend(responses.iter());
            vec![reply.message(&cid, rpt_vector::NOTIFICATION, &rdm_list(&list))]
        }
    }
}

enum Ended {
    /// Settings changed: reconnect straight away.
    Reconfigured,
    /// The dashboard took the node off the network.
    Offline,
    Redirect(SocketAddrV4),
    Shutdown,
    Failed(String),
}

fn session(node: &Mutex<Node>, address: SocketAddrV4, stop: &AtomicBool) -> Ended {
    let (entry, scope, domain, generation) = {
        let n = lock(node);
        let entry = ClientEntry {
            cid: n.cid,
            uid: n.uid,
            client_type: CLIENT_TYPE_DEVICE,
        };
        (
            entry,
            n.scope.clone(),
            n.search_domain.clone(),
            n.config_generation,
        )
    };
    let mut stream =
        match TcpStream::connect_timeout(&SocketAddr::V4(address), Duration::from_secs(5)) {
            Ok(s) => s,
            Err(e) => return Ended::Failed(format!("cannot connect to {address}: {e}")),
        };
    let setup = stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .and_then(|_| stream.set_write_timeout(Some(Duration::from_secs(5))))
        .and_then(|_| stream.set_nodelay(true))
        .and_then(|_| stream.write_all(&connect_message(&entry, &scope, &domain, 0)));
    if let Err(e) = setup {
        return Ended::Failed(e.to_string());
    }

    let mut framer = TcpFramer::default();
    let mut buf = [0u8; 4096];
    let mut my_uid = None;
    let mut last_received = Instant::now();
    let mut last_sent = Instant::now();
    loop {
        let (new_generation, by_llrp, online) = {
            let n = lock(node);
            (n.config_generation, n.reconfigured_by_llrp, n.online)
        };
        // Vanish without a goodbye, as a node that lost power would.
        if !online && !stop.load(Ordering::Relaxed) {
            return Ended::Offline;
        }
        let stopping = stop.load(Ordering::Relaxed);
        if stopping || new_generation != generation {
            let reason = if stopping {
                DISCONNECT_SHUTDOWN
            } else if by_llrp {
                DISCONNECT_LLRP_RECONFIGURE
            } else {
                DISCONNECT_RPT_RECONFIGURE
            };
            let msg = broker_message(&entry.cid, broker_vector::DISCONNECT, &reason.to_be_bytes());
            let _ = stream.write_all(&msg);
            return if stopping {
                Ended::Shutdown
            } else {
                Ended::Reconfigured
            };
        }

        match stream.read(&mut buf) {
            Ok(0) => return Ended::Failed("broker closed the connection".into()),
            Ok(n) => {
                framer.push(&buf[..n]);
                last_received = Instant::now();
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => return Ended::Failed(e.to_string()),
        }
        let messages = match framer.drain() {
            Ok(m) => m,
            Err(e) => return Ended::Failed(e.into()),
        };
        for root in messages {
            let mut out = Vec::new();
            if root.vector == ROOT_RPT {
                if let Some(uid) = my_uid {
                    out = handle_rpt(&mut lock(node), uid, &root);
                }
            } else if root.vector == ROOT_BROKER {
                let Some((vector, data)) = parse_broker(&root.data) else {
                    continue;
                };
                match vector {
                    broker_vector::CONNECT_REPLY if data.len() >= 16 => {
                        let status = be16(data);
                        if status != 0 {
                            return Ended::Failed(format!(
                                "broker refused us: {}",
                                refusal(status)
                            ));
                        }
                        my_uid = Some(Uid::read(&data[10..]));
                        lock(node).comms.broker = Some(address);
                        log!(
                            "Connected to broker {address} (scope '{scope}', broker UID {})",
                            Uid::read(&data[4..])
                        );
                    }
                    broker_vector::DISCONNECT => {
                        let reason = if data.len() >= 2 { be16(data) } else { 0 };
                        return Ended::Failed(format!("broker disconnected us (reason {reason})"));
                    }
                    broker_vector::REDIRECT_V4 if data.len() >= 6 => {
                        let ip = Ipv4Addr::new(data[0], data[1], data[2], data[3]);
                        return Ended::Redirect(SocketAddrV4::new(ip, be16(&data[4..])));
                    }
                    _ => {}
                }
            }
            for msg in out {
                if let Err(e) = stream.write_all(&msg) {
                    return Ended::Failed(e.to_string());
                }
                last_sent = Instant::now();
            }
        }

        let updates: Vec<Vec<u8>> = {
            let mut n = lock(node);
            let pending = n.take_updates();
            // Before the connect reply there is nobody to tell.
            my_uid.map_or_else(Vec::new, |uid| {
                pending
                    .iter()
                    .map(|(ep, u)| update_message(&n, uid, *ep, u))
                    .collect()
            })
        };
        for msg in updates {
            if let Err(e) = stream.write_all(&msg) {
                return Ended::Failed(e.to_string());
            }
            last_sent = Instant::now();
        }

        if last_received.elapsed() > HEARTBEAT_TIMEOUT {
            return Ended::Failed("broker heartbeat timed out".into());
        }
        if last_sent.elapsed() > HEARTBEAT_INTERVAL {
            if let Err(e) = stream.write_all(&broker_message(&entry.cid, broker_vector::NULL, &[]))
            {
                return Ended::Failed(e.to_string());
            }
            last_sent = Instant::now();
        }
    }
}

fn refusal(status: u16) -> &'static str {
    match status {
        1 => "scope mismatch",
        2 => "capacity exceeded",
        3 => "duplicate UID",
        4 => "invalid client entry",
        5 => "invalid UID",
        _ => "unknown reason",
    }
}

/// Keep the node connected to a broker until `stop` is set.
pub fn run(node: Arc<Mutex<Node>>, mdns: Option<ServiceDaemon>, stop: Arc<AtomicBool>) {
    let mut redirect = None;
    let mut last_error = String::new();
    let mut searching_for = String::new();
    while !stop.load(Ordering::Relaxed) {
        if !lock(&node).online {
            searching_for.clear();
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        let (scope, static_broker) = {
            let n = lock(&node);
            (n.scope.clone(), n.static_broker)
        };
        let address = redirect.take().or(static_broker).or_else(|| {
            if searching_for != scope {
                log!("Looking for a broker for scope '{scope}' via DNS-SD...");
                searching_for = scope.clone();
            }
            discovery::find_broker(mdns.as_ref()?, &scope, RETRY)
        });
        let Some(address) = address else {
            if mdns.is_none() {
                std::thread::sleep(RETRY);
            }
            continue;
        };
        // Discovery takes a while; the node may have been taken offline meanwhile.
        if !lock(&node).online {
            continue;
        }
        let ended = session(&node, address, &stop);
        let was_connected = lock(&node).comms.broker.take().is_some();
        match ended {
            Ended::Shutdown => break,
            Ended::Offline => log!("Node offline: broker connection dropped"),
            Ended::Reconfigured => {
                log!("Reconnecting with new settings");
                searching_for.clear();
            }
            Ended::Redirect(to) => redirect = Some(to),
            Ended::Failed(why) => {
                if was_connected {
                    let mut n = lock(&node);
                    n.comms.unhealthy_events = n.comms.unhealthy_events.saturating_add(1);
                }
                // Do not repeat the same failure every few seconds.
                if was_connected || why != last_error {
                    log!("{why}; retrying");
                    last_error = why;
                }
                searching_for = scope;
                std::thread::sleep(RETRY);
            }
        }
    }
}
