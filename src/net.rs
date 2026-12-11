//! Network interface selection and multicast sockets.

use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Interface {
    pub name: String,
    pub ip: Ipv4Addr,
    pub prefix_length: u8,
    pub mac: [u8; 6],
}

pub fn interfaces() -> Vec<Interface> {
    let mut out = Vec::new();
    for i in if_addrs::get_if_addrs().unwrap_or_default() {
        let if_addrs::IfAddr::V4(v4) = &i.addr else {
            continue;
        };
        let mac = mac_address::mac_address_by_name(&i.name)
            .ok()
            .flatten()
            .map(|m| m.bytes())
            // Recent macOS reports a placeholder (02:00:00:00:00:00) to most programs.
            .filter(|m| m[1..] != [0; 5])
            .unwrap_or_else(|| stand_in_mac(&i.name));
        out.push(Interface {
            name: i.name.clone(),
            ip: v4.ip,
            prefix_length: u32::from(v4.netmask).count_ones() as u8,
            mac,
        });
    }
    out
}

/// A locally administered MAC that is stable for this machine and interface.
fn stand_in_mac(interface: &str) -> [u8; 6] {
    let host = std::process::Command::new("hostname")
        .output()
        .map(|o| o.stdout)
        .unwrap_or_default();
    // FNV-1a
    let hash = host
        .iter()
        .chain(interface.as_bytes())
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, &b| {
            (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3)
        });
    let b = hash.to_be_bytes();
    [0x02, b[3], b[4], b[5], b[6], b[7]]
}

/// The interface named or addressed by `wanted`, or a sensible default.
pub fn pick_interface(wanted: Option<&str>) -> Result<Interface, String> {
    let all = interfaces();
    let found = match wanted {
        Some(w) => all.iter().find(|i| i.name == w || i.ip.to_string() == w),
        // Prefer a normal LAN address over VPN tunnels, link-local and loopback.
        None => all
            .iter()
            .find(|i| {
                i.ip.is_private() && !i.name.starts_with("utun") && !i.name.starts_with("bridge")
            })
            .or_else(|| all.iter().find(|i| !i.ip.is_loopback()))
            .or_else(|| all.first()),
    };
    found.cloned().ok_or_else(|| {
        let list: Vec<String> = all
            .iter()
            .map(|i| format!("{} ({})", i.name, i.ip))
            .collect();
        format!(
            "no matching network interface. Available: {}",
            list.join(", ")
        )
    })
}

/// A UDP socket on `port` that shares the port with other software on this machine
/// and sends multicast out of `interface`.
pub fn multicast_socket(port: u16, interface: Ipv4Addr) -> io::Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    #[cfg(unix)]
    s.set_reuse_port(true)?;
    s.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into())?;
    s.set_multicast_if_v4(&interface)?;
    s.set_multicast_loop_v4(true)?;
    s.set_multicast_ttl_v4(20)?;
    let s: UdpSocket = s.into();
    s.set_read_timeout(Some(Duration::from_millis(20)))?;
    Ok(s)
}
