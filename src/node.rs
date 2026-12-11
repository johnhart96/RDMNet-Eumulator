//! The emulated hardware: an Ethernet-to-DMX node (the RDMnet Device and its default
//! responder on endpoint 0) with several ports, each carrying virtual RDM fixtures.

use crate::acn::{Cid, be16, be32, padded, unpadded};
use crate::log;
use crate::rdm::{self, RdmMessage, Uid, nr, pid};
use crate::status::{self, Fault};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Instant;

/// ESTA manufacturer ID reserved for prototyping.
pub const PROTOTYPE_MANUFACTURER: u16 = 0x7FF0;
pub const MANUFACTURER_NAME: &str = "RDMnet Emulator";
pub const NODE_MODEL: &str = "Emulated 'DMX Node'";
const SOFTWARE_VERSION: &str = env!("CARGO_PKG_VERSION");
const STATIC_NONE: u8 = 0;
const STATIC_IPV4: u8 = 1;
/// The node reports a single network interface with this identifier.
const INTERFACE_ID: u32 = 1;

pub struct Slot {
    pub name: &'static str,
    /// (slot type, label ID) as used by SLOT_INFO.
    kind: u8,
    label_id: u16,
}

pub struct Personality {
    pub name: &'static str,
    pub slots: &'static [Slot],
}

pub struct Model {
    pub name: &'static str,
    id: u16,
    category: u16,
    pub personalities: &'static [Personality],
}

macro_rules! slot {
    ($name:literal, $id:expr) => {
        Slot {
            name: $name,
            kind: 0,
            label_id: $id,
        }
    };
    // A fine channel: the label ID holds the offset of its coarse channel.
    (fine $name:literal, $of:expr) => {
        Slot {
            name: $name,
            kind: 1,
            label_id: $of,
        }
    };
}

const DIM: Slot = slot!("Dimmer", 0x0001);
const PAN: Slot = slot!("Pan", 0x0101);
const TILT: Slot = slot!("Tilt", 0x0102);
const RED: Slot = slot!("Red", 0x0205);
const GREEN: Slot = slot!("Green", 0x0206);
const BLUE: Slot = slot!("Blue", 0x0207);
const WHITE: Slot = slot!("White", 0x0212);
const STROBE: Slot = slot!("Strobe", 0x0404);
const PAN_FINE: Slot = slot!(fine "Pan Fine", 0);
const TILT_FINE: Slot = slot!(fine "Tilt Fine", 2);

pub static MODELS: [Model; 3] = [
    Model {
        name: "Emu LED Par",
        id: 0x0001,
        category: 0x0101,
        personalities: &[
            Personality {
                name: "RGB",
                slots: &[RED, GREEN, BLUE],
            },
            Personality {
                name: "Dimmer RGB",
                slots: &[DIM, RED, GREEN, BLUE],
            },
            Personality {
                name: "RGBW",
                slots: &[RED, GREEN, BLUE, WHITE],
            },
        ],
    },
    Model {
        name: "Emu Moving Head",
        id: 0x0002,
        category: 0x0102,
        personalities: &[
            Personality {
                name: "Standard",
                slots: &[PAN, PAN_FINE, TILT, TILT_FINE, DIM, RED, GREEN, BLUE],
            },
            Personality {
                name: "Extended",
                slots: &[
                    PAN, PAN_FINE, TILT, TILT_FINE, DIM, RED, GREEN, BLUE, STROBE,
                ],
            },
        ],
    },
    Model {
        name: "Emu Dimmer",
        id: 0x0003,
        category: 0x0101,
        personalities: &[Personality {
            name: "1 Channel",
            slots: &[DIM],
        }],
    },
];

pub struct Fixture {
    pub uid: Uid,
    pub model: &'static Model,
    pub label: String,
    /// 1-based, as in RDM.
    pub personality: u8,
    pub address: u16,
    pub identify: bool,
    /// False while unplugged from the output. Not saved.
    pub online: bool,
    /// Faults currently raised. Not saved.
    pub faults: Vec<&'static Fault>,
    /// What STATUS_MESSAGES last returned.
    pub(crate) last_status: Vec<u8>,
    default_label: String,
    pub(crate) default_address: u16,
}

impl Fixture {
    pub(crate) fn new(uid: Uid, model: &'static Model, label: String, address: u16) -> Self {
        Fixture {
            uid,
            model,
            default_label: label.clone(),
            label,
            personality: 1,
            address,
            identify: false,
            online: true,
            faults: Vec::new(),
            last_status: Vec::new(),
            default_address: address,
        }
    }

    pub fn mode(&self) -> &'static Personality {
        &self.model.personalities[self.personality as usize - 1]
    }

    pub fn footprint(&self) -> u16 {
        self.mode().slots.len() as u16
    }

    fn is_default(&self) -> bool {
        self.label == self.default_label
            && self.personality == 1
            && self.address == self.default_address
    }
}

pub struct Endpoint {
    pub id: u16,
    pub label: String,
    /// sACN universe; 0 means unpatched.
    pub universe: u16,
    pub enabled: bool,
    pub identify: bool,
    /// The UID index to try for the next fixture added.
    pub(crate) next_index: u16,
    /// Changes whenever the list of fixtures does.
    pub(crate) change_number: u32,
    pub fixtures: Vec<Fixture>,
}

/// State of the TCP connection to a broker, for TCP_COMMS_STATUS.
#[derive(Default)]
pub struct Comms {
    pub broker: Option<SocketAddrV4>,
    pub unhealthy_events: u16,
}

pub struct NodeConfig {
    pub uid: Uid,
    pub mac: [u8; 6],
    /// Reported to controllers; changing it over RDM is not supported.
    pub interface_name: String,
    pub ip: Ipv4Addr,
    pub prefix_length: u8,
    pub label: String,
    pub scope: String,
    pub static_broker: Option<SocketAddrV4>,
    pub ports: u16,
    pub fixtures_per_port: u16,
    pub first_universe: u16,
}

impl Default for NodeConfig {
    fn default() -> Self {
        NodeConfig {
            uid: Uid::new(PROTOTYPE_MANUFACTURER, 0x0001_0000),
            mac: [0x02, 0, 0, 0, 0, 1],
            interface_name: "eth0".into(),
            ip: Ipv4Addr::new(192, 0, 2, 1),
            prefix_length: 24,
            label: NODE_MODEL.into(),
            scope: "default".into(),
            static_broker: None,
            ports: 4,
            fixtures_per_port: 4,
            first_universe: 1,
        }
    }
}

pub struct Node {
    pub uid: Uid,
    pub cid: Cid,
    pub mac: [u8; 6],
    interface_name: String,
    ip: Ipv4Addr,
    prefix_length: u8,
    pub label: String,
    pub identify: bool,
    /// False while the dashboard has taken the node off the network.
    pub online: bool,
    pub scope: String,
    pub search_domain: String,
    pub static_broker: Option<SocketAddrV4>,
    /// Bumped whenever the broker connection settings change.
    pub config_generation: u32,
    /// Set when the latest change arrived over LLRP rather than RPT.
    pub reconfigured_by_llrp: bool,
    pub comms: Comms,
    pub endpoints: Vec<Endpoint>,
    /// Unsolicited updates waiting to go to controllers: (endpoint, message).
    updates: Vec<(u16, RdmMessage)>,
    started: Instant,
}

/// A CID that stays the same between runs for a given UID.
pub fn cid_for(uid: Uid) -> Cid {
    let mut cid = *b"RDMEMU\0\0\0\0\0\0\0\0\0\0";
    cid[10..].copy_from_slice(&uid.bytes());
    cid[6] = 0x80; // UUID version 8 (custom)
    cid[8] = 0x80; // RFC 4122 variant
    cid
}

/// Fixture UIDs sit above the node's own so they never collide with it.
fn fixture_uid(node: Uid, port: u16, index: u16) -> Uid {
    let offset = ((port as u32) << 10) + index as u32;
    Uid::new(node.manu, node.device.wrapping_add(offset))
}

/// What became of an RDM command.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Response(Vec<RdmMessage>),
    /// A broadcast was applied; RDM sends no response.
    Broadcast,
    UnknownEndpoint,
    UnknownUid,
    InvalidCommandClass,
}

type Reply = Result<Vec<u8>, u16>;

impl Node {
    pub fn new(cfg: NodeConfig) -> Node {
        let mut endpoints = Vec::new();
        for port in 0..cfg.ports {
            let mut fixtures = Vec::new();
            let mut address = 1u16;
            for i in 0..cfg.fixtures_per_port {
                let model = &MODELS[i as usize % MODELS.len()];
                let footprint = model.personalities[0].slots.len() as u16;
                if address + footprint > 513 {
                    break;
                }
                let uid = fixture_uid(cfg.uid, port + 1, i);
                fixtures.push(Fixture::new(
                    uid,
                    model,
                    format!("{} {}.{}", model.name, port + 1, i + 1),
                    address,
                ));
                address += footprint;
            }
            endpoints.push(Endpoint {
                id: port + 1,
                label: format!("Port {}", port + 1),
                universe: cfg.first_universe + port,
                enabled: true,
                identify: false,
                next_index: cfg.fixtures_per_port,
                change_number: 1,
                fixtures,
            });
        }
        Node {
            cid: cid_for(cfg.uid),
            uid: cfg.uid,
            mac: cfg.mac,
            interface_name: cfg.interface_name,
            ip: cfg.ip,
            prefix_length: cfg.prefix_length,
            label: cfg.label,
            identify: false,
            online: true,
            scope: cfg.scope,
            search_domain: "local.".into(),
            static_broker: cfg.static_broker,
            config_generation: 0,
            reconfigured_by_llrp: false,
            comms: Comms::default(),
            endpoints,
            updates: Vec::new(),
            started: Instant::now(),
        }
    }

    pub(crate) fn fixture_uid(&self, port: u16, index: u16) -> Uid {
        fixture_uid(self.uid, port, index)
    }

    pub(crate) fn fixture_index(&self, port: u16, uid: Uid) -> u16 {
        uid.device.wrapping_sub(self.fixture_uid(port, 0).device) as u16
    }

    /// The parameter data a GET would return, without logging it.
    pub(crate) fn read_parameter(&mut self, endpoint: u16, get: &RdmMessage) -> Option<Vec<u8>> {
        let idx = match endpoint {
            0 => None,
            e => Some(
                self.endpoint(e)?
                    .fixtures
                    .iter()
                    .position(|f| f.uid == get.dest && f.online)?,
            ),
        };
        self.execute(endpoint, idx, get).ok()
    }

    pub(crate) fn queue_update(&mut self, endpoint: u16, update: RdmMessage) {
        // Nothing drains this while disconnected, so keep only the latest.
        if self.updates.len() >= 256 {
            self.updates.remove(0);
        }
        self.updates.push((endpoint, update));
    }

    pub fn take_updates(&mut self) -> Vec<(u16, RdmMessage)> {
        std::mem::take(&mut self.updates)
    }

    pub(crate) fn fixture_mut(&mut self, uid: Uid) -> Result<(u16, &mut Fixture), String> {
        self.endpoints
            .iter_mut()
            .find_map(|e| {
                let port = e.id;
                let f = e.fixtures.iter_mut().find(|f| f.uid == uid)?;
                Some((port, f))
            })
            .ok_or_else(|| format!("no fixture {uid}"))
    }

    pub fn endpoint(&self, id: u16) -> Option<&Endpoint> {
        self.endpoints.iter().find(|e| e.id == id)
    }

    fn endpoint_mut(&mut self, id: u16) -> Result<&mut Endpoint, u16> {
        self.endpoints
            .iter_mut()
            .find(|e| e.id == id)
            .ok_or(nr::ENDPOINT_NUMBER_INVALID)
    }

    /// Run an RDM command addressed to `endpoint` (0 = the node itself).
    pub fn handle_rdm(&mut self, endpoint: u16, cmd: &RdmMessage) -> Outcome {
        if cmd.command_class != rdm::GET && cmd.command_class != rdm::SET {
            return Outcome::InvalidCommandClass;
        }
        // Responders on the target endpoint, as indexes (None = default responder).
        let targets: Vec<(u16, Option<usize>)> = if endpoint == 0 {
            vec![(0, None)]
        } else {
            let chosen: Vec<&Endpoint> = self
                .endpoints
                .iter()
                .filter(|e| endpoint == 0xFFFF || e.id == endpoint)
                .collect();
            if chosen.is_empty() {
                return Outcome::UnknownEndpoint;
            }
            chosen
                .iter()
                .flat_map(|e| {
                    (0..e.fixtures.len())
                        .filter(|&i| e.fixtures[i].online)
                        .map(move |i| (e.id, Some(i)))
                })
                .collect()
        };

        if cmd.dest.is_broadcast() {
            if cmd.command_class == rdm::SET {
                for &(ep, idx) in &targets {
                    let uid = self.responder_uid(ep, idx);
                    if cmd.dest.is_broadcast_for(uid) {
                        let result = self.execute(ep, idx, cmd);
                        self.log_command(ep, uid, cmd, &result);
                    }
                }
            }
            return Outcome::Broadcast;
        }

        let Some(&(ep, idx)) = targets
            .iter()
            .find(|&&(ep, idx)| self.responder_uid(ep, idx) == cmd.dest)
        else {
            return Outcome::UnknownUid;
        };
        let result = self.execute(ep, idx, cmd);
        self.log_command(ep, cmd.dest, cmd, &result);
        Outcome::Response(match result {
            Err(reason) => vec![cmd.reply(cmd.dest, rdm::NACK, &reason.to_be_bytes())],
            Ok(data) if data.is_empty() => vec![cmd.reply(cmd.dest, rdm::ACK, &[])],
            Ok(data) => {
                let chunks: Vec<&[u8]> = data.chunks(rdm::RESPONSE_CHUNK).collect();
                let last = chunks.len() - 1;
                chunks
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let kind = if i == last {
                            rdm::ACK
                        } else {
                            rdm::ACK_OVERFLOW
                        };
                        cmd.reply(cmd.dest, kind, c)
                    })
                    .collect()
            }
        })
    }

    fn responder_uid(&self, endpoint: u16, idx: Option<usize>) -> Uid {
        match idx {
            None => self.uid,
            Some(i) => self
                .endpoint(endpoint)
                .map_or(self.uid, |e| e.fixtures[i].uid),
        }
    }

    fn log_command(&self, endpoint: u16, uid: Uid, cmd: &RdmMessage, result: &Reply) {
        let verb = if cmd.command_class == rdm::SET {
            "SET"
        } else {
            "GET"
        };
        let outcome = match result {
            Ok(d) => format!("ACK ({} bytes)", d.len()),
            Err(r) => format!("NACK 0x{r:04x}"),
        };
        // The source UID tells controllers apart; ETC's start 6574 or e574.
        log!(
            "RDM from {}: {verb} {} -> {uid} (endpoint {endpoint}): {outcome}",
            cmd.src,
            rdm::pid_name(cmd.pid)
        );
    }

    fn execute(&mut self, endpoint: u16, idx: Option<usize>, cmd: &RdmMessage) -> Reply {
        if cmd.sub_device != 0 {
            return Err(nr::SUB_DEVICE_OUT_OF_RANGE);
        }
        let set = cmd.command_class == rdm::SET;
        match idx {
            None => self.node_command(set, cmd.pid, &cmd.data),
            Some(i) => {
                let uptime_hours = (self.started.elapsed().as_secs() / 3600) as u32;
                let f = &mut self.endpoint_mut(endpoint)?.fixtures[i];
                fixture_command(f, set, cmd.pid, &cmd.data, uptime_hours)
            }
        }
    }

    fn node_command(&mut self, set: bool, p: u16, data: &[u8]) -> Reply {
        const SUPPORTED: &[u16] = &[
            pid::DEVICE_MODEL_DESCRIPTION,
            pid::MANUFACTURER_LABEL,
            pid::DEVICE_LABEL,
            pid::LIST_INTERFACES,
            pid::INTERFACE_LABEL,
            pid::INTERFACE_HARDWARE_ADDRESS,
            pid::IPV4_CURRENT_ADDRESS,
            pid::COMPONENT_SCOPE,
            pid::SEARCH_DOMAIN,
            pid::TCP_COMMS_STATUS,
            pid::ENDPOINT_LIST,
            pid::ENDPOINT_LIST_CHANGE,
            pid::IDENTIFY_ENDPOINT,
            pid::ENDPOINT_TO_UNIVERSE,
            pid::ENDPOINT_MODE,
            pid::ENDPOINT_LABEL,
            pid::ENDPOINT_RESPONDERS,
            pid::ENDPOINT_RESPONDER_LIST_CHANGE,
            pid::BINDING_CONTROL_FIELDS,
        ];
        match (p, set) {
            (pid::SUPPORTED_PARAMETERS, false) => Ok(u16_list(SUPPORTED)),
            (pid::DEVICE_INFO, false) => {
                // Data distribution product, no DMX footprint of its own.
                Ok(device_info(0x0100, 0x0801, 0, 0, 0, 0xFFFF, 0))
            }
            (pid::DEVICE_MODEL_DESCRIPTION, false) => Ok(NODE_MODEL.into()),
            (pid::MANUFACTURER_LABEL, false) => Ok(MANUFACTURER_NAME.into()),
            (pid::SOFTWARE_VERSION_LABEL, false) => Ok(SOFTWARE_VERSION.into()),
            (pid::DEVICE_LABEL, false) => Ok(self.label.clone().into_bytes()),
            (pid::DEVICE_LABEL, true) => {
                self.label = label_from(data)?;
                Ok(vec![])
            }
            (pid::IDENTIFY_DEVICE, false) => Ok(vec![self.identify as u8]),
            (pid::IDENTIFY_DEVICE, true) => {
                self.identify = bool_from(data)?;
                log!("*** Node identify {}", on_off(self.identify));
                Ok(vec![])
            }
            (pid::LIST_INTERFACES, false) => {
                let mut out = INTERFACE_ID.to_be_bytes().to_vec();
                out.extend(1u16.to_be_bytes()); // ARP hardware type: Ethernet
                Ok(out)
            }
            (
                pid::INTERFACE_LABEL | pid::INTERFACE_HARDWARE_ADDRESS | pid::IPV4_CURRENT_ADDRESS,
                false,
            ) => {
                if data.len() < 4 {
                    return Err(nr::FORMAT_ERROR);
                }
                if be32(data) != INTERFACE_ID {
                    return Err(nr::DATA_OUT_OF_RANGE);
                }
                let mut out = INTERFACE_ID.to_be_bytes().to_vec();
                match p {
                    pid::INTERFACE_LABEL => out.extend(self.interface_name.bytes().take(32)),
                    pid::INTERFACE_HARDWARE_ADDRESS => out.extend(self.mac),
                    _ => {
                        out.extend(self.ip.octets());
                        out.push(self.prefix_length);
                        out.push(2); // DHCP status unknown
                    }
                }
                Ok(out)
            }
            (pid::COMPONENT_SCOPE, false) => self.get_scope(data),
            (pid::COMPONENT_SCOPE, true) => self.set_scope(data),
            (pid::SEARCH_DOMAIN, false) => Ok(self.search_domain.clone().into_bytes()),
            (pid::SEARCH_DOMAIN, true) => {
                if data.len() > 231 {
                    return Err(nr::FORMAT_ERROR);
                }
                self.search_domain = unpadded(data);
                Ok(vec![])
            }
            (pid::TCP_COMMS_STATUS, false) => {
                let mut out = padded(&self.scope, 63);
                let (ip, port) = self
                    .comms
                    .broker
                    .map_or((Ipv4Addr::UNSPECIFIED, 0), |a| (*a.ip(), a.port()));
                out.extend(ip.octets());
                out.extend([0; 16]);
                out.extend(port.to_be_bytes());
                out.extend(self.comms.unhealthy_events.to_be_bytes());
                Ok(out)
            }
            (pid::TCP_COMMS_STATUS, true) => {
                if unpadded(data) != self.scope {
                    return Err(nr::UNKNOWN_SCOPE);
                }
                self.comms.unhealthy_events = 0;
                Ok(vec![])
            }
            (pid::ENDPOINT_LIST, false) => {
                let mut out = 1u32.to_be_bytes().to_vec(); // list change number
                for e in &self.endpoints {
                    out.extend(e.id.to_be_bytes());
                    out.push(0x01); // physical endpoint
                }
                Ok(out)
            }
            (pid::ENDPOINT_LIST_CHANGE, false) => Ok(1u32.to_be_bytes().to_vec()),
            (pid::ENDPOINT_RESPONDERS | pid::ENDPOINT_RESPONDER_LIST_CHANGE, false) => {
                let e = self.endpoint_mut(u16_from(data)?)?;
                let mut out = e.id.to_be_bytes().to_vec();
                out.extend(e.change_number.to_be_bytes());
                if p == pid::ENDPOINT_RESPONDERS {
                    let present = e.fixtures.iter().filter(|f| f.online);
                    out.extend(present.flat_map(|f| f.uid.bytes()));
                }
                Ok(out)
            }
            (pid::BINDING_CONTROL_FIELDS, false) => {
                if data.len() < 8 {
                    return Err(nr::FORMAT_ERROR);
                }
                let uid = Uid::read(&data[2..]);
                let e = self.endpoint_mut(be16(data))?;
                if !e.fixtures.iter().any(|f| f.uid == uid && f.online) {
                    return Err(nr::UNKNOWN_UID);
                }
                let mut out = data[..8].to_vec();
                out.extend([0; 8]); // control field and binding UID: not a proxied device
                Ok(out)
            }
            (pid::IDENTIFY_ENDPOINT, _) => {
                let e = self.endpoint_mut(u16_from(data)?)?;
                let mut out = e.id.to_be_bytes().to_vec();
                if set {
                    e.identify = bool_from(&data[2..])?;
                    log!("*** {} identify {}", e.label, on_off(e.identify));
                } else {
                    out.push(e.identify as u8);
                }
                Ok(out)
            }
            (pid::ENDPOINT_TO_UNIVERSE, _) => {
                let e = self.endpoint_mut(u16_from(data)?)?;
                let mut out = e.id.to_be_bytes().to_vec();
                if set {
                    let universe = u16_from(data.get(2..).unwrap_or_default())?;
                    if universe > 63_999 {
                        return Err(nr::DATA_OUT_OF_RANGE);
                    }
                    e.universe = universe;
                    log!("*** {} patched to universe {universe}", e.label);
                } else {
                    out.extend(e.universe.to_be_bytes());
                }
                Ok(out)
            }
            (pid::ENDPOINT_MODE, _) => {
                let e = self.endpoint_mut(u16_from(data)?)?;
                let mut out = e.id.to_be_bytes().to_vec();
                if set {
                    // 0 = disabled, 2 = DMX output. These ports cannot be inputs.
                    e.enabled = match data.get(2) {
                        Some(0) => false,
                        Some(2) => true,
                        Some(_) => return Err(nr::DATA_OUT_OF_RANGE),
                        None => return Err(nr::FORMAT_ERROR),
                    };
                } else {
                    out.push(if e.enabled { 2 } else { 0 });
                }
                Ok(out)
            }
            (pid::ENDPOINT_LABEL, _) => {
                let e = self.endpoint_mut(u16_from(data)?)?;
                let mut out = e.id.to_be_bytes().to_vec();
                if set {
                    e.label = label_from(&data[2..])?;
                } else {
                    out.extend(e.label.bytes());
                }
                Ok(out)
            }
            _ if p == pid::DEVICE_INFO
                || p == pid::SOFTWARE_VERSION_LABEL
                || SUPPORTED.contains(&p)
                || p == pid::SUPPORTED_PARAMETERS =>
            {
                Err(nr::UNSUPPORTED_COMMAND_CLASS)
            }
            _ => Err(nr::UNKNOWN_PID),
        }
    }

    fn get_scope(&self, data: &[u8]) -> Reply {
        if u16_from(data)? != 1 {
            return Err(nr::DATA_OUT_OF_RANGE); // only one scope slot
        }
        let mut out = 1u16.to_be_bytes().to_vec();
        out.extend(padded(&self.scope, 63));
        match self.static_broker {
            Some(a) => {
                out.push(STATIC_IPV4);
                out.extend(a.ip().octets());
                out.extend([0; 16]);
                out.extend(a.port().to_be_bytes());
            }
            None => {
                out.push(STATIC_NONE);
                out.extend([0; 22]);
            }
        }
        Ok(out)
    }

    fn set_scope(&mut self, data: &[u8]) -> Reply {
        if data.len() != 88 {
            return Err(nr::FORMAT_ERROR);
        }
        if be16(data) != 1 {
            return Err(nr::DATA_OUT_OF_RANGE);
        }
        let scope = unpadded(&data[2..65]);
        if scope.is_empty() {
            return Err(nr::DATA_OUT_OF_RANGE);
        }
        let static_broker = match data[65] {
            STATIC_NONE => None,
            STATIC_IPV4 => {
                let ip = Ipv4Addr::new(data[66], data[67], data[68], data[69]);
                Some(SocketAddrV4::new(ip, be16(&data[86..])))
            }
            // IPv6 brokers are not supported by this emulator.
            _ => return Err(nr::INVALID_STATIC_CONFIG_TYPE),
        };
        if scope != self.scope || static_broker != self.static_broker {
            log!("*** Scope changed to '{scope}' (static broker: {static_broker:?})");
            self.scope = scope;
            self.static_broker = static_broker;
            self.config_generation += 1;
            self.reconfigured_by_llrp = false;
        }
        Ok(vec![])
    }
}

fn fixture_command(f: &mut Fixture, set: bool, p: u16, data: &[u8], hours: u32) -> Reply {
    const SUPPORTED: &[u16] = &[
        pid::PRODUCT_DETAIL_ID_LIST,
        pid::DEVICE_MODEL_DESCRIPTION,
        pid::MANUFACTURER_LABEL,
        pid::DEVICE_LABEL,
        pid::FACTORY_DEFAULTS,
        pid::DMX_PERSONALITY,
        pid::DMX_PERSONALITY_DESCRIPTION,
        pid::DMX_START_ADDRESS,
        pid::SLOT_INFO,
        pid::SLOT_DESCRIPTION,
        pid::SENSOR_DEFINITION,
        pid::SENSOR_VALUE,
        pid::DEVICE_HOURS,
        pid::STATUS_MESSAGES,
        pid::STATUS_ID_DESCRIPTION,
        pid::CLEAR_STATUS_ID,
    ];
    match (p, set) {
        (pid::SUPPORTED_PARAMETERS, false) => Ok(u16_list(SUPPORTED)),
        (pid::DEVICE_INFO, false) => Ok(device_info(
            f.model.id,
            f.model.category,
            f.footprint(),
            f.personality,
            f.model.personalities.len() as u8,
            f.address,
            1,
        )),
        (pid::PRODUCT_DETAIL_ID_LIST, false) => Ok(u16_list(&[0x0004])), // LED
        (pid::DEVICE_MODEL_DESCRIPTION, false) => Ok(f.model.name.into()),
        (pid::MANUFACTURER_LABEL, false) => Ok(MANUFACTURER_NAME.into()),
        (pid::SOFTWARE_VERSION_LABEL, false) => Ok(SOFTWARE_VERSION.into()),
        (pid::DEVICE_LABEL, false) => Ok(f.label.clone().into_bytes()),
        (pid::DEVICE_LABEL, true) => {
            f.label = label_from(data)?;
            Ok(vec![])
        }
        (pid::IDENTIFY_DEVICE, false) => Ok(vec![f.identify as u8]),
        (pid::IDENTIFY_DEVICE, true) => {
            f.identify = bool_from(data)?;
            log!("*** {} identify {}", f.label, on_off(f.identify));
            Ok(vec![])
        }
        (pid::FACTORY_DEFAULTS, false) => Ok(vec![f.is_default() as u8]),
        (pid::FACTORY_DEFAULTS, true) => {
            f.label = f.default_label.clone();
            f.personality = 1;
            f.address = f.default_address;
            Ok(vec![])
        }
        (pid::DMX_PERSONALITY, false) => Ok(vec![f.personality, f.model.personalities.len() as u8]),
        (pid::DMX_PERSONALITY, true) => {
            let n = *data.first().ok_or(nr::FORMAT_ERROR)?;
            if n == 0 || n as usize > f.model.personalities.len() {
                return Err(nr::DATA_OUT_OF_RANGE);
            }
            f.personality = n;
            // Keep the whole footprint inside the universe.
            f.address = f.address.min(513 - f.footprint());
            Ok(vec![])
        }
        (pid::DMX_PERSONALITY_DESCRIPTION, false) => {
            let n = *data.first().ok_or(nr::FORMAT_ERROR)?;
            let mode = f
                .model
                .personalities
                .get((n as usize).wrapping_sub(1))
                .ok_or(nr::DATA_OUT_OF_RANGE)?;
            let mut out = vec![n];
            out.extend((mode.slots.len() as u16).to_be_bytes());
            out.extend(mode.name.bytes());
            Ok(out)
        }
        (pid::DMX_START_ADDRESS, false) => Ok(f.address.to_be_bytes().to_vec()),
        (pid::DMX_START_ADDRESS, true) => {
            let address = u16_from(data)?;
            if address == 0 || address > 513 - f.footprint() {
                return Err(nr::DATA_OUT_OF_RANGE);
            }
            f.address = address;
            log!("*** {} addressed to {address}", f.label);
            Ok(vec![])
        }
        (pid::SLOT_INFO, false) => Ok(f
            .mode()
            .slots
            .iter()
            .enumerate()
            .flat_map(|(i, s)| {
                let mut b = (i as u16).to_be_bytes().to_vec();
                b.push(s.kind);
                b.extend(s.label_id.to_be_bytes());
                b
            })
            .collect()),
        (pid::SLOT_DESCRIPTION, false) => {
            let n = u16_from(data)?;
            let slot = f
                .mode()
                .slots
                .get(n as usize)
                .ok_or(nr::DATA_OUT_OF_RANGE)?;
            let mut out = n.to_be_bytes().to_vec();
            out.extend(slot.name.bytes());
            Ok(out)
        }
        (pid::SENSOR_DEFINITION, false) => {
            if *data.first().ok_or(nr::FORMAT_ERROR)? != 0 {
                return Err(nr::DATA_OUT_OF_RANGE);
            }
            // Sensor 0: temperature, centigrade, no prefix.
            let mut out = vec![0, 0x00, 0x01, 0x00];
            for v in [-20i16, 100, 0, 70] {
                out.extend(v.to_be_bytes());
            }
            out.push(0); // no recorded value support
            out.extend(b"Temperature");
            Ok(out)
        }
        (pid::SENSOR_VALUE, _) => {
            let n = *data.first().ok_or(nr::FORMAT_ERROR)?;
            if n != 0 && !(set && n == 0xFF) {
                return Err(nr::DATA_OUT_OF_RANGE);
            }
            let present = if f.faults.iter().any(|x| x.key == "overtemp") {
                status::OVERHEATED
            } else {
                35 + (f.uid.device % 7) as i16
            };
            let mut out = vec![n];
            for v in [present, 0, 0, 0] {
                out.extend(v.to_be_bytes());
            }
            Ok(out)
        }
        (pid::DEVICE_HOURS, false) => Ok((1234 + hours).to_be_bytes().to_vec()),
        (pid::STATUS_MESSAGES, false) => status::messages(f, data),
        (pid::STATUS_ID_DESCRIPTION, false) => status::description(data),
        (pid::CLEAR_STATUS_ID, true) => {
            f.faults.clear();
            f.last_status.clear();
            log!("*** {} faults cleared by a controller", f.label);
            Ok(vec![])
        }
        _ if p == pid::DEVICE_INFO
            || p == pid::SOFTWARE_VERSION_LABEL
            || p == pid::SUPPORTED_PARAMETERS
            || SUPPORTED.contains(&p) =>
        {
            Err(nr::UNSUPPORTED_COMMAND_CLASS)
        }
        _ => Err(nr::UNKNOWN_PID),
    }
}

fn device_info(
    model: u16,
    category: u16,
    footprint: u16,
    personality: u8,
    personalities: u8,
    address: u16,
    sensors: u8,
) -> Vec<u8> {
    let mut out = vec![0x01, 0x00]; // RDM protocol 1.0
    out.extend(model.to_be_bytes());
    out.extend(category.to_be_bytes());
    out.extend(1u32.to_be_bytes()); // software version ID
    out.extend(footprint.to_be_bytes());
    out.extend([personality, personalities]);
    out.extend(address.to_be_bytes());
    out.extend([0, 0]); // sub-devices
    out.push(sensors);
    out
}

fn u16_list(v: &[u16]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_be_bytes()).collect()
}

fn u16_from(data: &[u8]) -> Result<u16, u16> {
    if data.len() < 2 {
        Err(nr::FORMAT_ERROR)
    } else {
        Ok(be16(data))
    }
}

fn bool_from(data: &[u8]) -> Result<bool, u16> {
    match data.first() {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        Some(_) => Err(nr::DATA_OUT_OF_RANGE),
        None => Err(nr::FORMAT_ERROR),
    }
}

fn label_from(data: &[u8]) -> Result<String, u16> {
    if data.len() > 32 {
        Err(nr::FORMAT_ERROR)
    } else {
        Ok(unpadded(data))
    }
}

fn on_off(v: bool) -> &'static str {
    if v { "ON" } else { "off" }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn controller() -> Uid {
        Uid::new(0x6574, 1)
    }

    fn run(n: &mut Node, ep: u16, dest: Uid, cc: u8, p: u16, data: &[u8]) -> Outcome {
        n.handle_rdm(ep, &RdmMessage::command(dest, controller(), cc, p, data))
    }

    fn ack(o: Outcome) -> Vec<u8> {
        match o {
            Outcome::Response(r) => {
                assert!(r.iter().all(|m| m.port_or_type != rdm::NACK), "NACK: {r:?}");
                r.into_iter().flat_map(|m| m.data).collect()
            }
            o => panic!("expected a response, got {o:?}"),
        }
    }

    #[test]
    fn every_advertised_pid_answers() {
        let mut n = Node::new(NodeConfig::default());
        let node = n.uid;
        let fixture = n.endpoints[0].fixtures[1].uid;
        for (ep, uid) in [(0, node), (1, fixture)] {
            let list = ack(run(
                &mut n,
                ep,
                uid,
                rdm::GET,
                pid::SUPPORTED_PARAMETERS,
                &[],
            ));
            // CLEAR_STATUS_ID can only be SET.
            for p in list
                .chunks(2)
                .map(be16)
                .filter(|&p| p != pid::CLEAR_STATUS_ID)
            {
                let arg: Vec<u8> = match p {
                    pid::COMPONENT_SCOPE
                    | pid::ENDPOINT_RESPONDERS
                    | pid::ENDPOINT_RESPONDER_LIST_CHANGE
                    | pid::IDENTIFY_ENDPOINT
                    | pid::ENDPOINT_TO_UNIVERSE
                    | pid::ENDPOINT_MODE
                    | pid::ENDPOINT_LABEL => vec![0, 1],
                    pid::BINDING_CONTROL_FIELDS => {
                        let mut v = vec![0, 1];
                        v.extend(fixture.bytes());
                        v
                    }
                    pid::INTERFACE_LABEL
                    | pid::INTERFACE_HARDWARE_ADDRESS
                    | pid::IPV4_CURRENT_ADDRESS => vec![0, 0, 0, 1],
                    pid::SLOT_DESCRIPTION => vec![0, 0],
                    pid::DMX_PERSONALITY_DESCRIPTION => vec![1],
                    pid::SENSOR_DEFINITION | pid::SENSOR_VALUE => vec![0],
                    pid::STATUS_MESSAGES => vec![status::ERROR],
                    pid::STATUS_ID_DESCRIPTION => vec![0, 0x21],
                    _ => vec![],
                };
                ack(run(&mut n, ep, uid, rdm::GET, p, &arg));
            }
        }
    }

    #[test]
    fn address_set_and_range_check() {
        let mut n = Node::new(NodeConfig::default());
        let uid = n.endpoints[0].fixtures[0].uid;
        ack(run(
            &mut n,
            1,
            uid,
            rdm::SET,
            pid::DMX_START_ADDRESS,
            &[1, 0],
        ));
        assert_eq!(n.endpoints[0].fixtures[0].address, 256);
        let out = run(&mut n, 1, uid, rdm::SET, pid::DMX_START_ADDRESS, &[2, 0]);
        let Outcome::Response(r) = out else { panic!() };
        assert_eq!(r[0].port_or_type, rdm::NACK);
        assert_eq!(be16(&r[0].data), nr::DATA_OUT_OF_RANGE);
        // The largest possible value must be refused too, not overflow.
        run(
            &mut n,
            1,
            uid,
            rdm::SET,
            pid::DMX_START_ADDRESS,
            &[0xFF, 0xFF],
        );
        assert_eq!(n.endpoints[0].fixtures[0].address, 256);
    }

    #[test]
    fn routing_errors_and_broadcast() {
        let mut n = Node::new(NodeConfig::default());
        let uid = n.uid;
        assert_eq!(
            run(&mut n, 9, uid, rdm::GET, pid::DEVICE_INFO, &[]),
            Outcome::UnknownEndpoint
        );
        assert_eq!(
            run(&mut n, 1, uid, rdm::GET, pid::DEVICE_INFO, &[]),
            Outcome::UnknownUid
        );
        assert_eq!(
            run(
                &mut n,
                0xFFFF,
                Uid::BROADCAST,
                rdm::SET,
                pid::IDENTIFY_DEVICE,
                &[1]
            ),
            Outcome::Broadcast
        );
        assert!(
            n.endpoints
                .iter()
                .flat_map(|e| &e.fixtures)
                .all(|f| f.identify)
        );
        assert!(!n.identify);
    }

    #[test]
    fn long_lists_overflow() {
        let mut n = Node::new(NodeConfig {
            fixtures_per_port: 60,
            ..Default::default()
        });
        let uid = n.uid;
        let out = run(&mut n, 0, uid, rdm::GET, pid::ENDPOINT_RESPONDERS, &[0, 1]);
        let Outcome::Response(r) = out else { panic!() };
        assert!(r.len() > 1);
        assert_eq!(r[0].port_or_type, rdm::ACK_OVERFLOW);
        assert_eq!(r.last().unwrap().port_or_type, rdm::ACK);
        let total: usize = r.iter().map(|m| m.data.len()).sum();
        assert_eq!(total, 6 + 6 * n.endpoints[0].fixtures.len());
    }

    #[test]
    fn scope_round_trip_bumps_generation() {
        let mut n = Node::new(NodeConfig::default());
        let uid = n.uid;
        let mut pd = vec![0, 1];
        pd.extend(padded("stage", 63));
        pd.push(STATIC_IPV4);
        pd.extend([10, 0, 0, 2]);
        pd.extend([0; 16]);
        pd.extend(8888u16.to_be_bytes());
        ack(run(&mut n, 0, uid, rdm::SET, pid::COMPONENT_SCOPE, &pd));
        assert_eq!(n.config_generation, 1);
        assert_eq!(n.static_broker, Some("10.0.0.2:8888".parse().unwrap()));
        assert_eq!(
            ack(run(&mut n, 0, uid, rdm::GET, pid::COMPONENT_SCOPE, &[0, 1])),
            pd
        );
    }
}
