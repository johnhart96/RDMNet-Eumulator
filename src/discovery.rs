//! DNS-SD discovery and advertisement of RDMnet brokers (`_rdmnet._tcp`).

use crate::acn::Cid;
use crate::rdm::Uid;
use mdns_sd::{IfKind, ServiceDaemon, ServiceEvent, ServiceInfo};
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, mdns_sd::Error>;

/// Brokers are registered under a per-scope subtype.
fn service_type(scope: &str) -> String {
    format!("_{scope}._sub._rdmnet._tcp.local.")
}

pub fn daemon(interface: Ipv4Addr) -> Result<ServiceDaemon> {
    let d = ServiceDaemon::new()?;
    d.disable_interface(IfKind::All)?;
    d.enable_interface(IfKind::Addr(IpAddr::V4(interface)))?;
    d.set_multicast_loop_v4(true)?;
    Ok(d)
}

/// Wait up to `timeout` for a broker serving `scope`.
pub fn find_broker(d: &ServiceDaemon, scope: &str, timeout: Duration) -> Option<SocketAddrV4> {
    let ty = service_type(scope);
    let events = d.browse(&ty).ok()?;
    let deadline = Instant::now() + timeout;
    let mut found = None;
    while found.is_none() {
        let left = deadline.checked_duration_since(Instant::now())?;
        match events.recv_timeout(left) {
            Ok(ServiceEvent::ServiceResolved(info)) => {
                if info
                    .get_property_val_str("E133Scope")
                    .is_some_and(|s| s != scope)
                {
                    continue;
                }
                // Prefer a routable address over link-local.
                let mut addrs: Vec<Ipv4Addr> = info.get_addresses_v4().into_iter().collect();
                addrs.sort_by_key(|a| (a.is_link_local(), *a));
                found = addrs
                    .first()
                    .map(|a| SocketAddrV4::new(*a, info.get_port()));
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let _ = d.stop_browse(&ty);
    found
}

/// Advertise a broker; returns the registered name, for unregistering.
pub fn advertise_broker(
    d: &ServiceDaemon,
    scope: &str,
    address: SocketAddrV4,
    cid: &Cid,
    uid: Uid,
) -> Result<String> {
    let instance = format!("RDMnet Emulator Broker {:08x}", uid.device);
    let host = format!("rdmnet-emulator-{:08x}.local.", uid.device);
    let cid: String = cid.iter().map(|b| format!("{b:02x}")).collect();
    let uid = format!("{:04x}{:08x}", uid.manu, uid.device);
    // TxtVers has to be the first key.
    let txt = [
        ("TxtVers", "1"),
        ("E133Scope", scope),
        ("E133Vers", "1"),
        ("CID", cid.as_str()),
        ("UID", uid.as_str()),
        ("Model", "RDMnet Emulator Broker"),
        ("Manuf", crate::node::MANUFACTURER_NAME),
    ];
    let info = ServiceInfo::new(
        &service_type(scope),
        &instance,
        &host,
        IpAddr::V4(*address.ip()),
        address.port(),
        &txt[..],
    )?;
    let name = info.get_fullname().to_string();
    d.register(info)?;
    Ok(name)
}
