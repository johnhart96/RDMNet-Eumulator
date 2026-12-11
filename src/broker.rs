//! A small RDMnet broker, for testing consoles that are only controllers.
//! It accepts RPT clients, keeps the client list and routes RPT messages.

use crate::acn::{self, Cid, ROOT_BROKER, ROOT_RPT, RootPdu, TcpFramer, unpadded};
use crate::device::{
    CLIENT_TYPE_CONTROLLER, CLIENT_TYPE_DEVICE, ClientEntry, HEARTBEAT_INTERVAL, HEARTBEAT_TIMEOUT,
    RptHeader, broker_message, broker_vector, parse_broker, rpt_status, rpt_vector,
};
use crate::rdm::Uid;
use crate::{lock, log};
use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CONNECT_OK: u16 = 0;
const SCOPE_MISMATCH: u16 = 1;
const CAPACITY_EXCEEDED: u16 = 2;
const DUPLICATE_UID: u16 = 3;
const INVALID_CLIENT_ENTRY: u16 = 4;
const INVALID_UID: u16 = 5;
const MAX_CLIENTS: usize = 64;
/// Messages queued for a client before we give up on it.
const QUEUE: usize = 1024;

struct Client {
    entry: ClientEntry,
    queue: SyncSender<Vec<u8>>,
    stream: TcpStream,
}

impl Client {
    fn send(&self, message: Vec<u8>) {
        if self.queue.try_send(message).is_err() {
            let _ = self.stream.shutdown(Shutdown::Both);
        }
    }
}

struct State {
    scope: String,
    cid: Cid,
    uid: Uid,
    clients: HashMap<u64, Client>,
    next_id: u64,
    /// Dynamic UIDs stay with a CID across reconnects.
    dynamic: HashMap<Cid, Uid>,
}

impl State {
    fn client_list(&self, vector: u16, entries: &[ClientEntry]) -> Vec<u8> {
        let data: Vec<u8> = entries.iter().flat_map(|e| e.pack()).collect();
        broker_message(&self.cid, vector, &data)
    }

    fn tell_controllers(&self, message: &[u8], except: u64) {
        for (id, c) in &self.clients {
            if *id != except && c.entry.client_type == CLIENT_TYPE_CONTROLLER {
                c.send(message.to_vec());
            }
        }
    }

    /// Validate a Client Connect and choose the client's UID.
    fn admit(&mut self, data: &[u8]) -> Result<ClientEntry, u16> {
        if data.len() < 63 + 2 + 231 + 1 {
            return Err(INVALID_CLIENT_ENTRY);
        }
        if unpadded(&data[..63]) != self.scope {
            return Err(SCOPE_MISMATCH);
        }
        let (mut entry, _) = ClientEntry::parse(&data[297..]).ok_or(INVALID_CLIENT_ENTRY)?;
        if entry.client_type > CLIENT_TYPE_CONTROLLER {
            return Err(INVALID_CLIENT_ENTRY);
        }
        if self.clients.len() >= MAX_CLIENTS {
            return Err(CAPACITY_EXCEEDED);
        }
        if entry.uid.manu & 0x8000 != 0 {
            // Only a request for a dynamic UID (device part 0) is valid here.
            if entry.uid.device != 0 || entry.uid.manu >= 0xFFF0 {
                return Err(INVALID_UID);
            }
            let next = self.dynamic.len() as u32 + 1;
            entry.uid = *self
                .dynamic
                .entry(entry.cid)
                .or_insert(Uid::new(entry.uid.manu, next));
        }
        if entry.uid == self.uid || self.clients.values().any(|c| c.entry.uid == entry.uid) {
            return Err(DUPLICATE_UID);
        }
        Ok(entry)
    }

    fn route(&self, from: u64, root: &RootPdu) {
        let Some(sender) = self.clients.get(&from) else {
            return;
        };
        let Some((vector, header, _)) = RptHeader::parse(&root.data) else {
            return;
        };
        if header.source != sender.entry.uid {
            return;
        }
        let message = acn::tcp_message(ROOT_RPT, &root.cid, &root.data);
        let dest = header.dest;
        let device_manufacturer = (dest.manu == Uid::ALL_DEVICES.manu && dest != Uid::ALL_DEVICES)
            .then_some((dest.device >> 16) as u16);
        let mut delivered = false;
        for (id, c) in &self.clients {
            let e = c.entry;
            let wanted = if dest == Uid::ALL_CONTROLLERS {
                e.client_type == CLIENT_TYPE_CONTROLLER
            } else if dest == Uid::ALL_DEVICES {
                e.client_type == CLIENT_TYPE_DEVICE && *id != from
            } else if let Some(m) = device_manufacturer {
                e.client_type == CLIENT_TYPE_DEVICE && e.uid.manu & 0x7FFF == m
            } else {
                e.uid == dest
            };
            if wanted {
                c.send(message.clone());
                delivered = true;
            }
        }
        let broadcast = dest.manu == 0xFFFC || dest.manu == 0xFFFD;
        if !delivered && !broadcast && vector == rpt_vector::REQUEST {
            sender.send(header.status(&self.cid, self.uid, rpt_status::UNKNOWN_RPT_UID));
        }
    }
}

fn serve(state: Arc<Mutex<State>>, mut stream: TcpStream) {
    let peer = stream
        .peer_addr()
        .map_or_else(|_| "?".into(), |a| a.to_string());
    if stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .is_err()
    {
        return;
    }
    let _ = stream.set_nodelay(true);
    let (queue, outgoing) = sync_channel::<Vec<u8>>(QUEUE);
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let cid = lock(&state).cid;
    let _ = writer.set_write_timeout(Some(Duration::from_secs(5)));
    let writer = std::thread::spawn(move || {
        loop {
            let message = match outgoing.recv_timeout(HEARTBEAT_INTERVAL) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => broker_message(&cid, broker_vector::NULL, &[]),
                Err(RecvTimeoutError::Disconnected) => break,
            };
            if writer.write_all(&message).is_err() {
                break;
            }
        }
        let _ = writer.shutdown(Shutdown::Both);
    });

    let mut framer = TcpFramer::default();
    let mut buf = [0u8; 4096];
    let mut last_received = Instant::now();
    let mut me: Option<u64> = None;
    'connection: while last_received.elapsed() < HEARTBEAT_TIMEOUT {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                framer.push(&buf[..n]);
                last_received = Instant::now();
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            Err(_) => break,
        }
        let Ok(messages) = framer.drain() else { break };
        for root in messages {
            let mut s = lock(&state);
            if root.vector == ROOT_RPT {
                if let Some(id) = me {
                    s.route(id, &root);
                }
                continue;
            }
            if root.vector != ROOT_BROKER {
                continue;
            }
            let Some((vector, data)) = parse_broker(&root.data) else {
                continue;
            };
            match (vector, me) {
                (broker_vector::CONNECT, None) => {
                    let admitted = s.admit(data);
                    let (status, uid) = match &admitted {
                        Ok(e) => (CONNECT_OK, e.uid),
                        Err(code) => (*code, Uid::new(0, 0)),
                    };
                    let mut reply = status.to_be_bytes().to_vec();
                    reply.extend(1u16.to_be_bytes());
                    reply.extend(s.uid.bytes());
                    reply.extend(uid.bytes());
                    let _ = queue.try_send(broker_message(
                        &s.cid,
                        broker_vector::CONNECT_REPLY,
                        &reply,
                    ));
                    let Ok(entry) = admitted else {
                        log!("Broker: refused {peer} (status {status})");
                        break 'connection;
                    };
                    let Ok(handle) = stream.try_clone() else {
                        break 'connection;
                    };
                    let id = s.next_id;
                    s.next_id += 1;
                    let kind = if entry.client_type == CLIENT_TYPE_CONTROLLER {
                        "controller"
                    } else {
                        "device"
                    };
                    log!("Broker: {kind} {} connected from {peer}", entry.uid);
                    s.clients.insert(
                        id,
                        Client {
                            entry,
                            queue: queue.clone(),
                            stream: handle,
                        },
                    );
                    let added = s.client_list(broker_vector::CLIENT_ADD, &[entry]);
                    s.tell_controllers(&added, id);
                    me = Some(id);
                }
                (broker_vector::FETCH_CLIENT_LIST, Some(id)) => {
                    let entries: Vec<ClientEntry> = s.clients.values().map(|c| c.entry).collect();
                    let list = s.client_list(broker_vector::CONNECTED_CLIENT_LIST, &entries);
                    if let Some(c) = s.clients.get(&id) {
                        c.send(list);
                    }
                }
                (broker_vector::DISCONNECT, _) => break 'connection,
                _ => {}
            }
        }
    }

    if let Some(id) = me {
        let mut s = lock(&state);
        if let Some(gone) = s.clients.remove(&id) {
            log!("Broker: {} disconnected", gone.entry.uid);
            let removed = s.client_list(broker_vector::CLIENT_REMOVE, &[gone.entry]);
            s.tell_controllers(&removed, id);
        }
    }
    // Closing the queue lets the writer flush what is left and exit.
    drop(queue);
    let _ = writer.join();
}

/// Accept clients on `listener` in the background.
pub fn spawn(listener: TcpListener, scope: String, cid: Cid, uid: Uid) {
    let state = Arc::new(Mutex::new(State {
        scope,
        cid,
        uid,
        clients: HashMap::new(),
        next_id: 0,
        dynamic: HashMap::new(),
    }));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let state = state.clone();
            std::thread::spawn(move || serve(state, stream));
        }
    });
}
