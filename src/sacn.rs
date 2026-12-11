//! ANSI E1.31 (sACN) receiver: priority, HTP merge, per-address priority (ETC 0xDD),
//! synchronisation, sequence checking and source loss.

use crate::acn::{self, Cid, ROOT_E131_DATA, ROOT_E131_EXTENDED, be16, be32, unpadded};
use crate::node::Node;
use crate::{lock, log, net};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const PORT: u16 = 5568;
pub const SOURCE_TIMEOUT: Duration = Duration::from_millis(2500);
const OPTION_PREVIEW: u8 = 0x80;
const OPTION_TERMINATED: u8 = 0x40;
const OPTION_FORCE_SYNC: u8 = 0x20;
const START_CODE_PRIORITY: u8 = 0xDD;

pub fn group(universe: u16) -> Ipv4Addr {
    let [hi, lo] = universe.to_be_bytes();
    Ipv4Addr::new(239, 255, hi, lo)
}

#[derive(Debug, PartialEq)]
pub struct DataPacket {
    pub cid: Cid,
    pub name: String,
    pub priority: u8,
    pub sync_address: u16,
    pub sequence: u8,
    pub options: u8,
    pub universe: u16,
    pub start_code: u8,
    pub slots: Vec<u8>,
}

#[derive(Debug, PartialEq)]
pub enum Packet {
    Data(DataPacket),
    Sync { address: u16 },
}

pub fn parse(bytes: &[u8]) -> Option<Packet> {
    let root = acn::parse_udp(bytes)?;
    let (f, _) = acn::split_pdu(&root.data)?;
    match root.vector {
        ROOT_E131_EXTENDED => {
            // vector 1 = synchronisation: sequence, sync address, reserved
            (f.len() >= 7 && be32(f) == 1).then(|| Packet::Sync {
                address: be16(&f[5..]),
            })
        }
        ROOT_E131_DATA => {
            // vector(4) name(64) priority(1) sync(2) sequence(1) options(1) universe(2)
            if f.len() < 75 || be32(f) != 2 {
                return None;
            }
            let (dmp, _) = acn::split_pdu(&f[75..])?;
            // vector, address type, first address, increment, count, values
            if dmp.len() < 9 || dmp[0] != 0x02 || dmp[1] != 0xA1 {
                return None;
            }
            let count = be16(&dmp[6..]) as usize;
            if !(1..=513).contains(&count) || dmp.len() < 8 + count {
                return None;
            }
            let universe = be16(&f[73..]);
            if !(1..=63_999).contains(&universe) && universe != 64_214 {
                return None;
            }
            Some(Packet::Data(DataPacket {
                cid: root.cid,
                name: unpadded(&f[4..68]),
                priority: f[68].min(200),
                sync_address: be16(&f[69..]),
                sequence: f[71],
                options: f[72],
                universe,
                start_code: dmp[8],
                slots: dmp[9..8 + count].to_vec(),
            }))
        }
        _ => None,
    }
}

struct Source {
    name: String,
    priority: u8,
    sequence: u8,
    last_data: Option<Instant>,
    last_seen: Instant,
    slots: [u8; 512],
    slot_priority: Option<([u8; 512], Instant)>,
    /// Data waiting for a synchronisation packet.
    held: Option<(u16, [u8; 512])>,
    packets: u64,
}

#[derive(Default)]
struct Universe {
    sources: HashMap<Cid, Source>,
}

pub struct SourceInfo {
    pub name: String,
    pub priority: u8,
    pub per_address: bool,
    pub packets: u64,
}

/// Received state for every universe the node is patched to.
#[derive(Default)]
pub struct Merger {
    universes: BTreeMap<u16, Universe>,
    /// Sync addresses for which a sync packet has been seen, and when it was.
    active_sync: BTreeMap<u16, Option<Instant>>,
}

impl Merger {
    pub fn data(&mut self, p: DataPacket, now: Instant) {
        let universe = self.universes.entry(p.universe).or_default();
        if p.options & OPTION_TERMINATED != 0 {
            if let Some(s) = universe.sources.remove(&p.cid) {
                log!("sACN universe {}: source '{}' ended", p.universe, s.name);
            }
            return;
        }
        if p.options & OPTION_PREVIEW != 0
            || (p.start_code != 0 && p.start_code != START_CODE_PRIORITY)
        {
            return;
        }
        let source = universe.sources.entry(p.cid).or_insert_with(|| {
            log!(
                "sACN universe {}: new source '{}' priority {}",
                p.universe,
                p.name,
                p.priority
            );
            Source {
                name: p.name.clone(),
                priority: p.priority,
                sequence: p.sequence.wrapping_sub(1),
                last_data: None,
                last_seen: now,
                slots: [0; 512],
                slot_priority: None,
                held: None,
                packets: 0,
            }
        });
        // E1.31 6.7.2: drop packets that arrive slightly out of order.
        let step = p.sequence.wrapping_sub(source.sequence) as i8;
        if step <= 0 && step > -20 {
            return;
        }
        source.sequence = p.sequence;
        source.last_seen = now;
        source.name = p.name;
        source.priority = p.priority;
        source.packets += 1;
        let mut slots = [0; 512];
        slots[..p.slots.len()].copy_from_slice(&p.slots);
        if p.start_code == START_CODE_PRIORITY {
            source.slot_priority = Some((slots, now));
        } else if p.sync_address != 0
            && self.active_sync.get(&p.sync_address).is_some_and(|last| {
                // Once sync is lost, hold the last look unless the source says not to.
                p.options & OPTION_FORCE_SYNC == 0
                    || last.is_some_and(|t| now.duration_since(t) < SOURCE_TIMEOUT)
            })
        {
            source.last_data = Some(now);
            source.held = Some((p.sync_address, slots));
        } else {
            source.last_data = Some(now);
            source.slots = slots;
            source.held = None;
        }
    }

    pub fn sync(&mut self, address: u16, now: Instant) {
        self.active_sync.insert(address, Some(now));
        for s in self
            .universes
            .values_mut()
            .flat_map(|u| u.sources.values_mut())
        {
            if let Some((a, slots)) = s.held
                && a == address
            {
                s.slots = slots;
                s.held = None;
            }
        }
    }

    /// Drop sources that have gone quiet.
    pub fn expire(&mut self, now: Instant) {
        for (n, u) in &mut self.universes {
            u.sources.retain(|_, s| {
                let alive = now.duration_since(s.last_seen) < SOURCE_TIMEOUT;
                if !alive {
                    log!("sACN universe {n}: source '{}' timed out", s.name);
                }
                alive
            });
            for s in u.sources.values_mut() {
                if s.slot_priority
                    .is_some_and(|(_, t)| now.duration_since(t) >= SOURCE_TIMEOUT)
                {
                    s.slot_priority = None;
                }
            }
        }
    }

    /// The merged DMX levels: highest priority wins, then highest level.
    pub fn levels(&self, universe: u16) -> [u8; 512] {
        let mut out = [0u8; 512];
        let mut winning = [0u16; 512];
        let Some(u) = self.universes.get(&universe) else {
            return out;
        };
        for s in u.sources.values().filter(|s| s.last_data.is_some()) {
            for i in 0..512 {
                // Per-address priority 0 means "not sourcing this slot". Universe
                // priority 0 is valid, so rank it above "nobody".
                let rank = match &s.slot_priority {
                    Some((p, _)) if p[i] == 0 => continue,
                    Some((p, _)) => p[i] as u16 + 1,
                    None => s.priority as u16 + 1,
                };
                if rank > winning[i] {
                    winning[i] = rank;
                    out[i] = s.slots[i];
                } else if rank == winning[i] {
                    out[i] = out[i].max(s.slots[i]);
                }
            }
        }
        out
    }

    pub fn sources(&self, universe: u16) -> Vec<SourceInfo> {
        let mut out: Vec<SourceInfo> = self
            .universes
            .get(&universe)
            .into_iter()
            .flat_map(|u| u.sources.values())
            .map(|s| SourceInfo {
                name: s.name.clone(),
                priority: s.priority,
                per_address: s.slot_priority.is_some(),
                packets: s.packets,
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Sync universes that sources currently ask us to listen on.
    fn sync_addresses(&self) -> BTreeSet<u16> {
        self.universes
            .values()
            .flat_map(|u| u.sources.values())
            .filter_map(|s| s.held.map(|(a, _)| a))
            .chain(self.active_sync.keys().copied())
            .collect()
    }
}

/// Receive sACN for the universes the node's ports are patched to.
pub fn spawn(
    node: Arc<Mutex<Node>>,
    merger: Arc<Mutex<Merger>>,
    interface: Ipv4Addr,
) -> std::io::Result<()> {
    let socket = net::multicast_socket(PORT, interface)?;
    std::thread::spawn(move || {
        let mut buf = [0u8; 1500];
        let mut joined: BTreeSet<u16> = BTreeSet::new();
        let mut sync_wanted: BTreeSet<u16> = BTreeSet::new();
        let mut next_check = Instant::now();
        loop {
            let packet = socket
                .recv_from(&mut buf)
                .ok()
                .and_then(|(n, _)| parse(&buf[..n]));
            let patched: BTreeSet<u16> = {
                let n = lock(&node);
                n.endpoints
                    .iter()
                    .filter(|e| n.online && e.enabled && e.universe != 0)
                    .map(|e| e.universe)
                    .collect()
            };
            let now = Instant::now();
            match packet {
                Some(Packet::Data(p)) if patched.contains(&p.universe) => {
                    if p.sync_address != 0 {
                        sync_wanted.insert(p.sync_address);
                    }
                    lock(&merger).data(p, now);
                }
                Some(Packet::Sync { address }) => lock(&merger).sync(address, now),
                _ => {}
            }
            if now < next_check {
                continue;
            }
            next_check = now + Duration::from_millis(250);
            let mut m = lock(&merger);
            m.expire(now);
            m.universes.retain(|u, _| patched.contains(u));
            let mut wanted = patched;
            wanted.extend(m.sync_addresses());
            wanted.extend(&sync_wanted);
            drop(m);
            for &u in wanted.difference(&joined) {
                match socket.join_multicast_v4(&group(u), &interface) {
                    Ok(()) => log!("sACN listening on universe {u} ({})", group(u)),
                    Err(e) => log!("sACN could not join universe {u}: {e}"),
                }
            }
            for &u in joined.difference(&wanted) {
                let _ = socket.leave_multicast_v4(&group(u), &interface);
            }
            joined = wanted;
        }
    });
    Ok(())
}

/// Build a data packet, as a console would.
pub fn data_packet(p: &DataPacket) -> Vec<u8> {
    let mut values = vec![p.start_code];
    values.extend(&p.slots);
    let dmp = acn::short_pdu(&[
        &[0x02, 0xA1, 0, 0, 0, 1],
        &(values.len() as u16).to_be_bytes(),
        &values,
    ]);
    let framing = acn::short_pdu(&[
        &2u32.to_be_bytes(),
        &acn::padded(&p.name, 64),
        &[p.priority],
        &p.sync_address.to_be_bytes(),
        &[p.sequence, p.options],
        &p.universe.to_be_bytes(),
        &dmp,
    ]);
    let mut out = vec![0x00, 0x10, 0x00, 0x00];
    out.extend_from_slice(acn::ACN_ID);
    out.extend(acn::short_pdu(&[
        &ROOT_E131_DATA.to_be_bytes(),
        &p.cid,
        &framing,
    ]));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(src: u8, priority: u8, sequence: u8, slots: &[u8]) -> DataPacket {
        DataPacket {
            cid: [src; 16],
            name: format!("src{src}"),
            priority,
            sync_address: 0,
            sequence,
            options: 0,
            universe: 1,
            start_code: 0,
            slots: slots.to_vec(),
        }
    }

    #[test]
    fn full_universe_round_trip_has_standard_size() {
        let p = packet(1, 100, 3, &[42; 512]);
        let bytes = data_packet(&p);
        assert_eq!(bytes.len(), 638);
        assert_eq!(parse(&bytes), Some(Packet::Data(p)));
    }

    #[test]
    fn priority_then_htp() {
        let mut m = Merger::default();
        let t = Instant::now();
        m.data(packet(1, 100, 1, &[10, 200]), t);
        m.data(packet(2, 100, 1, &[50, 60]), t);
        assert_eq!(m.levels(1)[..2], [50, 200]);
        m.data(packet(3, 150, 1, &[1, 2]), t);
        assert_eq!(m.levels(1)[..2], [1, 2]);
        m.expire(t + SOURCE_TIMEOUT);
        assert_eq!(m.levels(1)[..2], [0, 0]);
    }

    #[test]
    fn per_address_priority() {
        let mut m = Merger::default();
        let t = Instant::now();
        m.data(packet(1, 100, 1, &[10, 10]), t);
        m.data(packet(2, 100, 1, &[99, 99]), t);
        let mut pap = packet(2, 100, 2, &[0, 200]);
        pap.start_code = START_CODE_PRIORITY;
        m.data(pap, t);
        assert_eq!(m.levels(1)[..2], [10, 99]);
    }

    #[test]
    fn stale_sequence_and_termination() {
        let mut m = Merger::default();
        let t = Instant::now();
        m.data(packet(1, 100, 10, &[10]), t);
        m.data(packet(1, 100, 9, &[99]), t);
        assert_eq!(m.levels(1)[0], 10);
        let mut end = packet(1, 100, 11, &[0]);
        end.options = OPTION_TERMINATED;
        m.data(end, t);
        assert!(m.sources(1).is_empty());
    }

    #[test]
    fn synchronised_data_waits_for_sync() {
        let mut m = Merger::default();
        let t = Instant::now();
        m.sync(7, t);
        let mut p = packet(1, 100, 1, &[80]);
        p.sync_address = 7;
        m.data(p, t);
        assert_eq!(m.levels(1)[0], 0);
        m.sync(7, t);
        assert_eq!(m.levels(1)[0], 80);
    }
}
