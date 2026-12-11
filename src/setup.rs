//! Editing the emulated rig, and saving it between runs.

use crate::node::{Endpoint, Fixture, MODELS, Model, Node};
use crate::rdm::{self, RdmMessage, Uid, pid};
use serde::{Deserialize, Serialize};
use std::path::Path;

const MAX_PORTS: usize = 64;
/// Fixture UIDs available on each port (see `Node::fixture_uid`).
const INDEXES_PER_PORT: u16 = 1024;
const MAX_ADD: u16 = 64;

#[derive(Serialize, Deserialize, PartialEq, Debug)]
pub struct Setup {
    pub label: String,
    pub ports: Vec<PortSetup>,
}

#[derive(Serialize, Deserialize, PartialEq, Debug)]
pub struct PortSetup {
    pub label: String,
    pub universe: u16,
    pub enabled: bool,
    pub next_index: u16,
    pub fixtures: Vec<FixtureSetup>,
}

#[derive(Serialize, Deserialize, PartialEq, Debug)]
pub struct FixtureSetup {
    /// Which of the port's UIDs this fixture has. Stored relative to the node's UID.
    pub index: u16,
    pub model: String,
    pub label: String,
    pub mode: u8,
    pub address: u16,
    pub default_address: u16,
}

/// One change requested by the web page.
#[derive(Deserialize, Debug)]
#[serde(tag = "action", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Edit {
    Node {
        label: String,
    },
    Port {
        port: u16,
        label: Option<String>,
        universe: Option<u16>,
        enabled: Option<bool>,
    },
    AddFixtures {
        port: u16,
        model: String,
        count: u16,
        /// First start address; the next free one if omitted.
        address: Option<u16>,
    },
    Fixture {
        uid: String,
        label: Option<String>,
        address: Option<u16>,
        mode: Option<u8>,
    },
    RemoveFixture {
        uid: String,
    },
    Fault {
        uid: String,
        fault: String,
        active: bool,
    },
    FixtureOnline {
        uid: String,
        online: bool,
    },
    NodeOnline {
        online: bool,
    },
}

fn model_named(name: &str) -> Result<&'static Model, String> {
    MODELS
        .iter()
        .find(|m| m.name == name)
        .ok_or_else(|| format!("unknown fixture type '{name}'"))
}

fn check_label(label: &str) -> Result<(), String> {
    if label.len() > 32 {
        Err("names can be at most 32 bytes".into())
    } else {
        Ok(())
    }
}

fn check_universe(universe: u16) -> Result<(), String> {
    if universe > 63_999 {
        Err("universe must be 0 (unpatched) to 63999".into())
    } else {
        Ok(())
    }
}

fn check_address(address: u16, footprint: u16) -> Result<(), String> {
    let last = 513 - footprint;
    if address == 0 || address > last {
        Err(format!("start address must be 1 to {last}"))
    } else {
        Ok(())
    }
}

/// Shorten to the 32 bytes RDM allows, keeping whole characters.
fn clip(label: &str) -> String {
    let mut end = label.len().min(32);
    while !label.is_char_boundary(end) {
        end -= 1;
    }
    label[..end].to_string()
}

impl Node {
    pub fn setup(&self) -> Setup {
        Setup {
            label: self.label.clone(),
            ports: self
                .endpoints
                .iter()
                .map(|e| PortSetup {
                    label: e.label.clone(),
                    universe: e.universe,
                    enabled: e.enabled,
                    next_index: e.next_index,
                    fixtures: e
                        .fixtures
                        .iter()
                        .map(|f| FixtureSetup {
                            index: self.fixture_index(e.id, f.uid),
                            model: f.model.name.into(),
                            label: f.label.clone(),
                            mode: f.personality,
                            address: f.address,
                            default_address: f.default_address,
                        })
                        .collect(),
                })
                .collect(),
        }
    }

    /// Replace the rig with a saved one. Nothing changes if it is invalid.
    pub fn load_setup(&mut self, setup: Setup) -> Result<(), String> {
        if setup.ports.is_empty() || setup.ports.len() > MAX_PORTS {
            return Err(format!("there must be 1 to {MAX_PORTS} ports"));
        }
        let mut endpoints = Vec::new();
        for (i, p) in setup.ports.into_iter().enumerate() {
            let id = i as u16 + 1;
            check_universe(p.universe)?;
            let mut fixtures: Vec<Fixture> = Vec::new();
            for s in p.fixtures {
                let model = model_named(&s.model)?;
                if s.index >= INDEXES_PER_PORT {
                    return Err(format!("fixture index {} is too large", s.index));
                }
                let uid = self.fixture_uid(id, s.index);
                if fixtures.iter().any(|f| f.uid == uid) {
                    return Err(format!("port {id} repeats fixture index {}", s.index));
                }
                if s.mode == 0 || s.mode as usize > model.personalities.len() {
                    return Err(format!("{} has no mode {}", model.name, s.mode));
                }
                let default_label = default_label(model, id, s.index);
                let mut f = Fixture::new(uid, model, default_label, s.default_address);
                f.personality = s.mode;
                check_address(s.address, f.footprint())?;
                f.address = s.address;
                f.label = clip(&s.label);
                fixtures.push(f);
            }
            endpoints.push(Endpoint {
                id,
                label: clip(&p.label),
                universe: p.universe,
                enabled: p.enabled,
                identify: false,
                next_index: p.next_index % INDEXES_PER_PORT,
                change_number: 1,
                fixtures,
            });
        }
        self.label = clip(&setup.label);
        self.endpoints = endpoints;
        Ok(())
    }

    /// Apply a change from the web page and tell connected controllers about it.
    pub fn edit(&mut self, edit: Edit) -> Result<(), String> {
        match edit {
            Edit::Node { label } => {
                check_label(&label)?;
                self.label = label;
                self.announce(0, self.uid, pid::DEVICE_LABEL, &[]);
            }
            Edit::Port {
                port,
                label,
                universe,
                enabled,
            } => {
                label.as_deref().map(check_label).transpose()?;
                universe.map(check_universe).transpose()?;
                let e = self.port_mut(port)?;
                let mut changed = Vec::new();
                if let Some(l) = label {
                    e.label = l;
                    changed.push(pid::ENDPOINT_LABEL);
                }
                if let Some(u) = universe {
                    e.universe = u;
                    changed.push(pid::ENDPOINT_TO_UNIVERSE);
                }
                if let Some(on) = enabled {
                    e.enabled = on;
                    changed.push(pid::ENDPOINT_MODE);
                }
                for p in changed {
                    self.announce(0, self.uid, p, &port.to_be_bytes());
                }
            }
            Edit::AddFixtures {
                port,
                model,
                count,
                address,
            } => self.add_fixtures(port, model_named(&model)?, count, address)?,
            Edit::Fixture {
                uid,
                label,
                address,
                mode,
            } => {
                label.as_deref().map(check_label).transpose()?;
                let (port, i) = self.find_fixture(&uid)?;
                let f = &mut self.port_mut(port)?.fixtures[i];
                let mode = mode.unwrap_or(f.personality);
                let slots = f
                    .model
                    .personalities
                    .get((mode as usize).wrapping_sub(1))
                    .ok_or("no such mode")?
                    .slots
                    .len() as u16;
                if let Some(a) = address {
                    check_address(a, slots)?;
                }
                let mut changed = Vec::new();
                if mode != f.personality {
                    f.personality = mode;
                    changed.push(pid::DMX_PERSONALITY);
                }
                // A longer mode may push the fixture back to stay inside the universe.
                let new_address = address.unwrap_or(f.address).min(513 - slots);
                if new_address != f.address {
                    f.address = new_address;
                    changed.push(pid::DMX_START_ADDRESS);
                }
                if let Some(l) = label {
                    f.label = l;
                    changed.push(pid::DEVICE_LABEL);
                }
                let uid = f.uid;
                for p in changed {
                    self.announce(port, uid, p, &[]);
                }
            }
            Edit::RemoveFixture { uid } => {
                let (port, i) = self.find_fixture(&uid)?;
                self.port_mut(port)?.fixtures.remove(i);
                self.responders_changed(port)?;
            }
            Edit::Fault { uid, fault, active } => self.set_fault(uid.parse()?, &fault, active)?,
            Edit::FixtureOnline { uid, online } => self.set_fixture_online(uid.parse()?, online)?,
            Edit::NodeOnline { online } => self.online = online,
        }
        Ok(())
    }

    fn add_fixtures(
        &mut self,
        port: u16,
        model: &'static Model,
        count: u16,
        address: Option<u16>,
    ) -> Result<(), String> {
        if count == 0 || count > MAX_ADD {
            return Err(format!("add 1 to {MAX_ADD} fixtures at a time"));
        }
        let footprint = model.personalities[0].slots.len() as u16;
        let e = self.port_mut(port)?;
        let next_free = e
            .fixtures
            .iter()
            .map(|f| f.address + f.footprint())
            .max()
            .unwrap_or(1);
        let first = address.unwrap_or(next_free);
        // The whole run has to fit, so that nothing is added when it cannot.
        let end = first as u32 + footprint as u32 * count as u32;
        if first == 0 || end > 513 {
            return Err(format!(
                "{count} x {} at address {first} does not fit in 512 slots",
                model.name
            ));
        }
        if e.fixtures.len() + count as usize > INDEXES_PER_PORT as usize {
            return Err("that port is full".into());
        }
        for n in 0..count {
            // Do not reuse a removed fixture's UID until all the others are used.
            let e = self.port_mut(port)?;
            let mut index = e.next_index;
            let (start, used): (u16, Vec<Uid>) =
                (index, e.fixtures.iter().map(|f| f.uid).collect());
            while used.contains(&self.fixture_uid(port, index)) {
                index = (index + 1) % INDEXES_PER_PORT;
                if index == start {
                    return Err("that port is full".into());
                }
            }
            let uid = self.fixture_uid(port, index);
            let e = self.port_mut(port)?;
            e.next_index = (index + 1) % INDEXES_PER_PORT;
            let label = default_label(model, port, index);
            e.fixtures
                .push(Fixture::new(uid, model, label, first + n * footprint));
        }
        self.responders_changed(port).map_err(Into::into)
    }

    fn port_mut(&mut self, port: u16) -> Result<&mut Endpoint, &'static str> {
        self.endpoints
            .iter_mut()
            .find(|e| e.id == port)
            .ok_or("no such port")
    }

    fn find_fixture(&self, uid: &str) -> Result<(u16, usize), String> {
        let uid: Uid = uid.parse()?;
        self.endpoints
            .iter()
            .find_map(|e| {
                let i = e.fixtures.iter().position(|f| f.uid == uid)?;
                Some((e.id, i))
            })
            .ok_or_else(|| format!("no fixture {uid}"))
    }

    pub(crate) fn responders_changed(&mut self, port: u16) -> Result<(), &'static str> {
        self.port_mut(port)?.change_number += 1;
        self.announce(
            0,
            self.uid,
            pid::ENDPOINT_RESPONDER_LIST_CHANGE,
            &port.to_be_bytes(),
        );
        Ok(())
    }

    /// Queue an unsolicited update carrying what a GET would now return.
    fn announce(&mut self, endpoint: u16, responder: Uid, p: u16, argument: &[u8]) {
        let mut get = RdmMessage::command(responder, Uid::new(0, 0), rdm::GET, p, argument);
        get.port_or_type = 1;
        let Some(data) = self.read_parameter(endpoint, &get) else {
            return;
        };
        let mut update = get.reply(responder, rdm::ACK, &data);
        update.dest = Uid::BROADCAST;
        self.queue_update(endpoint, update);
    }
}

pub fn default_label(model: &Model, port: u16, index: u16) -> String {
    format!("{} {port}.{}", model.name, index + 1)
}

pub fn load(path: &Path) -> Result<Option<Setup>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Write via a temporary file so that a crash cannot leave half a setup behind.
pub fn save(path: &Path, setup: &Setup) -> Result<(), String> {
    let text = serde_json::to_string_pretty(setup).map_err(|e| e.to_string())?;
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, text)
        .and_then(|_| std::fs::rename(&temporary, path))
        .map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::NodeConfig;

    fn node() -> Node {
        Node::new(NodeConfig::default())
    }

    fn edit(n: &mut Node, json: &str) -> Result<(), String> {
        n.edit(serde_json::from_str(json).expect("valid edit"))
    }

    #[test]
    fn edits_survive_save_and_load() {
        let mut n = node();
        edit(&mut n, r#"{"action":"node","label":"FOH"}"#).unwrap();
        edit(
            &mut n,
            r#"{"action":"port","port":2,"universe":20,"label":"Truss"}"#,
        )
        .unwrap();
        let uid = n.endpoints[1].fixtures[0].uid.to_string();
        edit(
            &mut n,
            &format!(r#"{{"action":"remove-fixture","uid":"{uid}"}}"#),
        )
        .unwrap();
        edit(
            &mut n,
            r#"{"action":"add-fixtures","port":2,"model":"Emu Dimmer","count":3,"address":100}"#,
        )
        .unwrap();
        let added: Vec<u16> = n.endpoints[1].fixtures[3..]
            .iter()
            .map(|f| f.address)
            .collect();
        assert_eq!(added, [100, 101, 102]);
        assert!(
            n.endpoints[1]
                .fixtures
                .iter()
                .all(|f| f.uid.to_string() != uid)
        );

        let dir = std::env::temp_dir().join(format!("rdmnet-emu-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("setup.json");
        save(&path, &n.setup()).unwrap();
        let mut restored = node();
        restored.load_setup(load(&path).unwrap().unwrap()).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(restored.setup(), n.setup());
        assert_eq!(
            restored.endpoints[1].fixtures[0].uid,
            n.endpoints[1].fixtures[0].uid
        );
    }

    #[test]
    fn bad_edits_change_nothing() {
        let mut n = node();
        let before = n.setup();
        let uid = n.endpoints[0].fixtures[0].uid.to_string();
        for bad in [
            r#"{"action":"port","port":9,"universe":1}"#.to_string(),
            r#"{"action":"port","port":1,"universe":64000,"label":"x"}"#.to_string(),
            r#"{"action":"add-fixtures","port":1,"model":"Nope","count":1}"#.to_string(),
            r#"{"action":"add-fixtures","port":1,"model":"Emu Moving Head","count":64,"address":500}"#
                .to_string(),
            format!(r#"{{"action":"fixture","uid":"{uid}","address":65535}}"#),
            format!(r#"{{"action":"fixture","uid":"{uid}","mode":0,"label":"x"}}"#),
        ] {
            assert!(edit(&mut n, &bad).is_err(), "{bad}");
        }
        assert_eq!(n.setup(), before);
        assert!(n.take_updates().is_empty());
    }

    #[test]
    fn controllers_are_told_about_edits() {
        let mut n = node();
        edit(&mut n, r#"{"action":"port","port":2,"universe":20}"#).unwrap();
        edit(
            &mut n,
            r#"{"action":"add-fixtures","port":3,"model":"Emu LED Par","count":1}"#,
        )
        .unwrap();
        let updates = n.take_updates();
        let seen: Vec<(u16, u16, Vec<u8>)> = updates
            .iter()
            .map(|(ep, m)| (*ep, m.pid, m.data.clone()))
            .collect();
        assert_eq!(
            seen,
            [
                (0, pid::ENDPOINT_TO_UNIVERSE, vec![0, 2, 0, 20]),
                (
                    0,
                    pid::ENDPOINT_RESPONDER_LIST_CHANGE,
                    vec![0, 3, 0, 0, 0, 2]
                ),
            ]
        );
        assert_eq!(updates[0].1.command_class, rdm::GET + 1);
    }
}
