//! A pretend console talks to the emulated node through the built-in broker over TCP.

use rdmnet_emulator::acn::{ROOT_BROKER, ROOT_RPT, RootPdu, TcpFramer, be16};
use rdmnet_emulator::device::{self, *};
use rdmnet_emulator::node::{Node, NodeConfig, cid_for};
use rdmnet_emulator::rdm::{self, RdmMessage, Uid, pid};
use rdmnet_emulator::{broker, lock};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Console {
    stream: TcpStream,
    framer: TcpFramer,
    queue: VecDeque<RootPdu>,
    cid: [u8; 16],
    uid: Uid,
    sequence: u32,
}

impl Console {
    fn connect(address: SocketAddrV4, scope: &str) -> (Console, u16) {
        let stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut c = Console {
            stream,
            framer: TcpFramer::default(),
            queue: VecDeque::new(),
            cid: [0xC0; 16],
            uid: Uid::new(0xE574, 0), // ask for a dynamic UID
            sequence: 0,
        };
        let entry = ClientEntry {
            cid: c.cid,
            uid: c.uid,
            client_type: CLIENT_TYPE_CONTROLLER,
        };
        c.stream
            .write_all(&connect_message(&entry, scope, "local.", 1))
            .unwrap();
        let (vector, data) = c.broker_message();
        assert_eq!(vector, broker_vector::CONNECT_REPLY);
        c.uid = Uid::read(&data[10..]);
        (c, be16(&data))
    }

    fn next(&mut self) -> RootPdu {
        loop {
            if let Some(m) = self.queue.pop_front() {
                return m;
            }
            let mut buf = [0; 4096];
            let n = self
                .stream
                .read(&mut buf)
                .expect("timed out waiting for the broker");
            assert_ne!(n, 0, "connection closed");
            self.framer.push(&buf[..n]);
            self.queue.extend(self.framer.drain().unwrap());
        }
    }

    fn broker_message(&mut self) -> (u16, Vec<u8>) {
        let m = self.next();
        assert_eq!(m.vector, ROOT_BROKER);
        let (v, d) = parse_broker(&m.data).unwrap();
        (v, d.to_vec())
    }

    fn client_list(&mut self) -> (u16, Vec<ClientEntry>) {
        let (vector, data) = self.broker_message();
        let mut rest = &data[..];
        let mut out = Vec::new();
        while let Some((e, next)) = ClientEntry::parse(rest) {
            out.push(e);
            rest = next;
        }
        (vector, out)
    }

    /// Send an RDM command and return the RPT vector, header and body of the answer.
    fn request(
        &mut self,
        device: Uid,
        endpoint: u16,
        target: Uid,
        cc: u8,
        p: u16,
        data: &[u8],
    ) -> (u32, RptHeader, Vec<u8>) {
        self.sequence += 1;
        let header = RptHeader {
            source: self.uid,
            source_endpoint: 0,
            dest: device,
            dest_endpoint: endpoint,
            sequence: self.sequence,
        };
        let cmd = RdmMessage::command(target, self.uid, cc, p, data);
        let msg = header.message(&self.cid, rpt_vector::REQUEST, &rdm_list(&[&cmd]));
        self.stream.write_all(&msg).unwrap();
        let m = self.next();
        assert_eq!(m.vector, ROOT_RPT);
        let (vector, header, inner) = RptHeader::parse(&m.data).unwrap();
        assert_eq!(header.sequence, self.sequence);
        (vector, header, inner.to_vec())
    }
}

#[test]
fn console_discovers_and_controls_node() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let SocketAddr::V4(address) = listener.local_addr().unwrap() else {
        panic!()
    };
    let broker_uid = Uid::new(0x7FF0, 99);
    broker::spawn(listener, "default".into(), cid_for(broker_uid), broker_uid);

    // A console on the wrong scope is turned away.
    assert_eq!(Console::connect(address, "elsewhere").1, 1);

    let (mut console, status) = Console::connect(address, "default");
    assert_eq!(status, 0);
    assert_ne!(console.uid.device, 0, "broker should assign a dynamic UID");

    let node = Arc::new(Mutex::new(Node::new(NodeConfig {
        static_broker: Some(address),
        ..Default::default()
    })));
    let node_uid = lock(&node).uid;
    let fixture = lock(&node).endpoints[1].fixtures[0].uid;
    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let (node, stop) = (node.clone(), stop.clone());
        std::thread::spawn(move || device::run(node, None, stop))
    };

    let (vector, added) = console.client_list();
    assert_eq!(vector, broker_vector::CLIENT_ADD);
    assert_eq!(
        (added[0].uid, added[0].client_type),
        (node_uid, CLIENT_TYPE_DEVICE)
    );

    let fetch = broker_message(&console.cid, broker_vector::FETCH_CLIENT_LIST, &[]);
    console.stream.write_all(&fetch).unwrap();
    let (vector, clients) = console.client_list();
    assert_eq!(
        (vector, clients.len()),
        (broker_vector::CONNECTED_CLIENT_LIST, 2)
    );

    // GET: the notification goes back to us, with our command then the response.
    let (vector, header, body) =
        console.request(node_uid, 0, node_uid, rdm::GET, pid::ENDPOINT_LIST, &[]);
    assert_eq!(
        (vector, header.dest),
        (rpt_vector::NOTIFICATION, console.uid)
    );
    let list = parse_rdm_list(&body).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].command_class, rdm::GET);
    assert_eq!(list[1].data.len(), 4 + 4 * 3);

    // SET on a fixture is announced to all controllers.
    let (vector, header, body) = console.request(
        node_uid,
        2,
        fixture,
        rdm::SET,
        pid::DMX_START_ADDRESS,
        &[0, 100],
    );
    assert_eq!(
        (vector, header.dest),
        (rpt_vector::NOTIFICATION, Uid::ALL_CONTROLLERS)
    );
    assert_eq!(parse_rdm_list(&body).unwrap()[1].dest, Uid::BROADCAST);
    assert_eq!(lock(&node).endpoints[1].fixtures[0].address, 100);

    // Outputs are configured on the node itself, naming the output in the data.
    for (p, data) in [
        (pid::ENDPOINT_TO_UNIVERSE, &[0, 2, 0, 20][..]),
        (pid::ENDPOINT_LABEL, b"\0\x02Truss"),
        (pid::ENDPOINT_MODE, &[0, 2, 0]),
        (pid::IDENTIFY_ENDPOINT, &[0, 2, 1]),
    ] {
        let (vector, header, body) = console.request(node_uid, 0, node_uid, rdm::SET, p, data);
        assert_eq!(
            (vector, header.dest),
            (rpt_vector::NOTIFICATION, Uid::ALL_CONTROLLERS)
        );
        assert_eq!(parse_rdm_list(&body).unwrap()[1].data, [0, 2]);
    }
    {
        let n = lock(&node);
        let output = n.endpoint(2).unwrap();
        assert_eq!((output.universe, output.label.as_str()), (20, "Truss"));
        assert!(!output.enabled && output.identify);
    }

    // Errors come back as RPT status messages.
    let (vector, _, body) = console.request(node_uid, 40, fixture, rdm::GET, pid::DEVICE_INFO, &[]);
    assert_eq!(vector, rpt_vector::STATUS);
    assert_eq!(be16(&body[3..]), rpt_status::UNKNOWN_ENDPOINT);
    let nobody = Uid::new(0x1234, 5);
    let (vector, _, body) = console.request(nobody, 0, nobody, rdm::GET, pid::DEVICE_INFO, &[]);
    assert_eq!(vector, rpt_vector::STATUS);
    assert_eq!(be16(&body[3..]), rpt_status::UNKNOWN_RPT_UID);

    // A fault raised on the dashboard reaches the console unprompted.
    let raise = format!(r#"{{"action":"fault","uid":"{fixture}","fault":"lamp","active":true}}"#);
    lock(&node)
        .edit(serde_json::from_str(&raise).unwrap())
        .unwrap();
    let m = console.next();
    let (vector, header, inner) = RptHeader::parse(&m.data).unwrap();
    assert_eq!(
        (vector, header.dest, header.source_endpoint),
        (rpt_vector::NOTIFICATION, Uid::ALL_CONTROLLERS, 2)
    );
    let update = &parse_rdm_list(inner).unwrap()[0];
    assert_eq!((update.pid, update.src), (pid::STATUS_MESSAGES, fixture));

    // Taking the node offline removes it; bringing it back reconnects it.
    let power = |online: bool| {
        let edit = format!(r#"{{"action":"node-online","online":{online}}}"#);
        lock(&node)
            .edit(serde_json::from_str(&edit).unwrap())
            .unwrap();
    };
    power(false);
    let (vector, removed) = console.client_list();
    assert_eq!(
        (vector, removed[0].uid),
        (broker_vector::CLIENT_REMOVE, node_uid)
    );
    power(true);
    let (vector, added) = console.client_list();
    assert_eq!(
        (vector, added[0].uid),
        (broker_vector::CLIENT_ADD, node_uid)
    );

    // Stopping the node removes it from the console's list.
    stop.store(true, Ordering::Relaxed);
    thread.join().unwrap();
    let (vector, removed) = console.client_list();
    assert_eq!(
        (vector, removed[0].uid),
        (broker_vector::CLIENT_REMOVE, node_uid)
    );
}
