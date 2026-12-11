//! Faults that can be raised on a fixture, reported as E1.20 status messages.

use crate::node::{Fixture, Node};
use crate::rdm::{self, RdmMessage, Uid, nr, pid};

/// E1.20 status types. A "cleared" notice is the same value plus `CLEARED`.
pub const ADVISORY: u8 = 0x02;
pub const WARNING: u8 = 0x03;
pub const ERROR: u8 = 0x04;
const CLEARED: u8 = 0x10;
const GET_LAST_MESSAGE: u8 = 0x01;

/// What the temperature sensor reads while a fixture is overheating.
pub const OVERHEATED: i16 = 85;

pub struct Fault {
    /// Name used by the web page.
    pub key: &'static str,
    pub name: &'static str,
    pub severity: u8,
    /// E1.20 status message ID and its two data values.
    id: u16,
    data: [i16; 2],
}

impl Fault {
    pub fn severity_name(&self) -> &'static str {
        match self.severity {
            ADVISORY => "advisory",
            WARNING => "warning",
            _ => "error",
        }
    }

    /// One entry of STATUS_MESSAGES, for the root device (sub-device 0).
    fn entry(&self, status_type: u8) -> Vec<u8> {
        let mut out = vec![0, 0, status_type];
        out.extend(self.id.to_be_bytes());
        for v in self.data {
            out.extend(v.to_be_bytes());
        }
        out
    }
}

macro_rules! fault {
    ($key:literal, $name:literal, $severity:expr, $id:expr, $data:expr) => {
        Fault {
            key: $key,
            name: $name,
            severity: $severity,
            id: $id,
            data: $data,
        }
    };
}

pub static FAULTS: [Fault; 6] = [
    fault!("lamp", "Lamp failed to strike", ERROR, 0x0012, [0, 0]),
    fault!("breaker", "Breaker tripped", ERROR, 0x0042, [0, 0]),
    fault!("load", "Lamp or cable failure", ERROR, 0x0046, [0, 0]),
    fault!(
        "overtemp",
        "Over temperature",
        WARNING,
        0x0021,
        [0, OVERHEATED]
    ),
    fault!("calibration", "Calibration failed", WARNING, 0x0001, [0, 0]),
    fault!("not-ready", "Not ready", ADVISORY, 0x0051, [0, 0]),
];

/// GET STATUS_MESSAGES: active faults at least as severe as the type asked for.
pub(crate) fn messages(f: &mut Fixture, data: &[u8]) -> Result<Vec<u8>, u16> {
    let wanted = *data.first().ok_or(nr::FORMAT_ERROR)?;
    match wanted {
        0 => Ok(vec![]),
        GET_LAST_MESSAGE => Ok(f.last_status.clone()),
        ADVISORY..=ERROR => {
            f.last_status = f
                .faults
                .iter()
                .filter(|x| x.severity >= wanted)
                .flat_map(|x| x.entry(x.severity))
                .collect();
            Ok(f.last_status.clone())
        }
        _ => Err(nr::DATA_OUT_OF_RANGE),
    }
}

/// GET STATUS_ID_DESCRIPTION.
pub(crate) fn description(data: &[u8]) -> Result<Vec<u8>, u16> {
    let id = match data {
        [a, b, ..] => u16::from_be_bytes([*a, *b]),
        _ => return Err(nr::FORMAT_ERROR),
    };
    FAULTS
        .iter()
        .find(|x| x.id == id)
        .map(|x| x.name.into())
        .ok_or(nr::DATA_OUT_OF_RANGE)
}

impl Node {
    /// Raise or clear a fault and tell connected controllers.
    pub(crate) fn set_fault(&mut self, uid: Uid, key: &str, active: bool) -> Result<(), String> {
        let fault = FAULTS
            .iter()
            .find(|x| x.key == key)
            .ok_or_else(|| format!("unknown fault '{key}'"))?;
        let (port, f) = self.fixture_mut(uid)?;
        if f.faults.iter().any(|x| x.key == key) == active {
            return Ok(());
        }
        if active {
            f.faults.push(fault);
        } else {
            f.faults.retain(|x| x.key != key);
        }
        // An unplugged fixture cannot report anything.
        if f.online {
            let cleared = if active { 0 } else { CLEARED };
            self.report_status(port, uid, fault.entry(fault.severity | cleared));
        }
        Ok(())
    }

    /// Plug a fixture in or unplug it from its output.
    pub(crate) fn set_fixture_online(&mut self, uid: Uid, online: bool) -> Result<(), String> {
        let (port, f) = self.fixture_mut(uid)?;
        if f.online == online {
            return Ok(());
        }
        f.online = online;
        f.identify = false;
        let faults: Vec<u8> = f.faults.iter().flat_map(|x| x.entry(x.severity)).collect();
        self.responders_changed(port)?;
        if online && !faults.is_empty() {
            self.report_status(port, uid, faults);
        }
        Ok(())
    }

    fn report_status(&mut self, port: u16, uid: Uid, entries: Vec<u8>) {
        let get = RdmMessage::command(uid, Uid::new(0, 0), rdm::GET, pid::STATUS_MESSAGES, &[]);
        let mut update = get.reply(uid, rdm::ACK, &entries);
        update.dest = Uid::BROADCAST;
        self.queue_update(port, update);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::{NodeConfig, Outcome};

    fn get(n: &mut Node, ep: u16, uid: Uid, p: u16, data: &[u8]) -> Outcome {
        let cmd = RdmMessage::command(uid, Uid::new(0x6574, 1), rdm::GET, p, data);
        n.handle_rdm(ep, &cmd)
    }

    fn data(o: Outcome) -> Vec<u8> {
        let Outcome::Response(r) = o else {
            panic!("expected a response, got {o:?}")
        };
        assert_eq!(r[0].port_or_type, rdm::ACK);
        r[0].data.clone()
    }

    #[test]
    fn faults_are_reported_and_cleared() {
        let mut n = Node::new(NodeConfig::default());
        let uid = n.endpoints[0].fixtures[0].uid;
        n.set_fault(uid, "overtemp", true).unwrap();
        n.set_fault(uid, "lamp", true).unwrap();
        assert!(n.set_fault(uid, "nonsense", true).is_err());

        // Pushed to controllers as they happen.
        let pushed = n.take_updates();
        assert_eq!(pushed.len(), 2);
        assert_eq!(pushed[0].1.pid, pid::STATUS_MESSAGES);
        assert_eq!(pushed[0].1.data, [0, 0, WARNING, 0, 0x21, 0, 0, 0, 85]);

        let all = data(get(&mut n, 1, uid, pid::STATUS_MESSAGES, &[ADVISORY]));
        assert_eq!(all.len(), 18);
        let errors = data(get(&mut n, 1, uid, pid::STATUS_MESSAGES, &[ERROR]));
        assert_eq!(errors, [0, 0, ERROR, 0, 0x12, 0, 0, 0, 0]);
        assert_eq!(
            data(get(
                &mut n,
                1,
                uid,
                pid::STATUS_MESSAGES,
                &[GET_LAST_MESSAGE]
            )),
            errors
        );
        assert_eq!(
            data(get(&mut n, 1, uid, pid::SENSOR_VALUE, &[0]))[1..3],
            [0, 85]
        );

        n.set_fault(uid, "lamp", false).unwrap();
        assert_eq!(n.take_updates()[0].1.data[2], 0x14);

        // A controller can clear the rest.
        let clear = RdmMessage::command(
            uid,
            Uid::new(0x6574, 1),
            rdm::SET,
            pid::CLEAR_STATUS_ID,
            &[],
        );
        n.handle_rdm(1, &clear);
        assert!(data(get(&mut n, 1, uid, pid::STATUS_MESSAGES, &[ADVISORY])).is_empty());
    }

    #[test]
    fn an_offline_fixture_disappears_and_returns() {
        let mut n = Node::new(NodeConfig::default());
        let (node, uid) = (n.uid, n.endpoints[0].fixtures[0].uid);
        let responders = |n: &mut Node| data(get(n, 0, node, pid::ENDPOINT_RESPONDERS, &[0, 1]));
        let before = responders(&mut n);

        n.set_fixture_online(uid, false).unwrap();
        let pushed = n.take_updates();
        assert_eq!(pushed[0].1.pid, pid::ENDPOINT_RESPONDER_LIST_CHANGE);
        assert_eq!(responders(&mut n).len(), before.len() - 6);
        assert_eq!(
            get(&mut n, 1, uid, pid::DEVICE_INFO, &[]),
            Outcome::UnknownUid
        );
        n.set_fault(uid, "lamp", true).unwrap();
        assert!(n.take_updates().is_empty());

        n.set_fixture_online(uid, true).unwrap();
        assert_eq!(responders(&mut n)[6..], before[6..]);
        let pushed: Vec<u16> = n.take_updates().iter().map(|(_, m)| m.pid).collect();
        assert_eq!(
            pushed,
            [pid::ENDPOINT_RESPONDER_LIST_CHANGE, pid::STATUS_MESSAGES]
        );
    }
}
