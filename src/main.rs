use clap::Parser;
use rdmnet_emulator::node::{Node, NodeConfig, PROTOTYPE_MANUFACTURER, cid_for};
use rdmnet_emulator::rdm::Uid;
use rdmnet_emulator::sacn::Merger;
use rdmnet_emulator::{broker, device, discovery, llrp, lock, log, net, sacn, setup, web};
use std::io::IsTerminal;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Emulates an RDMnet (E1.33) DMX node that also receives sACN (E1.31).
#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// Network interface name or IPv4 address (default: first LAN interface)
    #[arg(short, long)]
    interface: Option<String>,

    /// List network interfaces and exit
    #[arg(long)]
    list_interfaces: bool,

    /// Also run an RDMnet broker, if the console does not provide one
    #[arg(long)]
    broker: bool,

    /// TCP port for --broker
    #[arg(long, default_value_t = 8888)]
    broker_port: u16,

    /// Connect to the broker at IP:PORT instead of discovering one
    #[arg(long, conflicts_with = "broker")]
    connect: Option<SocketAddrV4>,

    /// RDMnet scope
    #[arg(long, default_value = "default")]
    scope: String,

    /// Number of DMX ports (RDMnet endpoints)
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u16).range(1..=64))]
    ports: u16,

    /// Virtual RDM fixtures on each port
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u16).range(0..=200))]
    fixtures: u16,

    /// sACN universe of port 1; later ports count upwards
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..=63900))]
    universe: u16,

    /// Node label shown to controllers
    #[arg(long, default_value = "Emulated DMX Node")]
    label: String,

    /// Static RDM UID (default: derived from the interface's MAC address)
    #[arg(long)]
    uid: Option<Uid>,

    /// Where changes to the ports and fixtures are saved
    #[arg(long, default_value = "rdmnet-emulator.json")]
    config: PathBuf,

    /// Set aside the saved setup and start from the command-line options
    #[arg(long)]
    reset: bool,

    /// Address for the web dashboard
    #[arg(long, default_value = "127.0.0.1:8080")]
    http: String,

    /// Disable the web dashboard
    #[arg(long)]
    no_http: bool,
}

fn quit_on_q(stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            let Ok(line) = line else { break };
            if line.trim().eq_ignore_ascii_case("q") {
                log!("Quitting, disconnecting...");
                stop.store(true, Ordering::Relaxed);
                break;
            }
        }
    });
}

/// Save the setup whenever the dashboard or a controller changes it.
fn save_changes(node: Arc<Mutex<Node>>, path: PathBuf, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    let mut saved = lock(&node).setup();
    std::thread::spawn(move || {
        loop {
            let stopping = stop.load(Ordering::Relaxed);
            let current = lock(&node).setup();
            if current != saved {
                match setup::save(&path, &current) {
                    Ok(()) => saved = current,
                    Err(e) => log!("Could not save the setup: {e}"),
                }
            }
            if stopping {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    })
}

fn run(args: Args) -> Result<(), String> {
    if args.list_interfaces {
        for i in net::interfaces() {
            println!("{:10} {}", i.name, i.ip);
        }
        return Ok(());
    }
    if args.scope.is_empty() || args.scope.len() > 62 {
        return Err("scope must be 1 to 62 bytes".into());
    }
    if args.label.len() > 32 {
        return Err("label must be at most 32 bytes".into());
    }
    let iface = net::pick_interface(args.interface.as_deref())?;
    // 22 bits of the MAC, shifted up to leave room for the fixtures' and broker's UIDs.
    let uid = args.uid.unwrap_or_else(|| {
        let m = iface.mac;
        let id = u32::from_be_bytes([0, m[3], m[4], m[5]]) & 0x003F_FFFF;
        Uid::new(PROTOTYPE_MANUFACTURER, (id << 8) | 1)
    });
    if uid.manu == 0 || uid.manu >= 0x8000 || !(1..0xFFFE_0000).contains(&uid.device) {
        return Err(format!(
            "UID {uid} is not usable: manufacturer must be 0001-7fff and device 00000001-fffdffff"
        ));
    }
    let static_broker = if args.broker {
        Some(SocketAddrV4::new(iface.ip, args.broker_port))
    } else {
        args.connect
    };
    let node = Arc::new(Mutex::new(Node::new(NodeConfig {
        uid,
        mac: iface.mac,
        interface_name: iface.name.clone(),
        ip: iface.ip,
        prefix_length: iface.prefix_length,
        label: args.label,
        scope: args.scope.clone(),
        static_broker,
        ports: args.ports,
        fixtures_per_port: args.fixtures,
        first_universe: args.universe,
    })));
    if args.reset && args.config.exists() {
        let aside = args.config.with_extension("json.bak");
        std::fs::rename(&args.config, &aside)
            .map_err(|e| format!("{}: {e}", args.config.display()))?;
        log!("Saved setup moved to {}", aside.display());
    }
    if let Some(saved) = setup::load(&args.config)? {
        lock(&node)
            .load_setup(saved)
            .map_err(|e| format!("{}: {e}", args.config.display()))?;
        log!(
            "Using the setup saved in {} (--ports, --fixtures, --universe and --label \
             are ignored; --reset to start again)",
            args.config.display()
        );
    }
    log!(
        "Interface {} ({}), node UID {uid}, scope '{}'",
        iface.name,
        iface.ip,
        args.scope
    );

    let mdns = match discovery::daemon(iface.ip) {
        Ok(d) => Some(d),
        Err(e) => {
            log!("DNS-SD unavailable: {e}");
            None
        }
    };

    let mut advertised = None;
    if args.broker {
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, args.broker_port))
            .map_err(|e| format!("broker port {}: {e}", args.broker_port))?;
        let broker_uid = Uid::new(uid.manu, uid.device + 1);
        let broker_cid = cid_for(broker_uid);
        broker::spawn(listener, args.scope.clone(), broker_cid, broker_uid);
        let address = SocketAddrV4::new(iface.ip, args.broker_port);
        log!("Broker listening on {address}");
        if let Some(d) = &mdns {
            match discovery::advertise_broker(d, &args.scope, address, &broker_cid, broker_uid) {
                Ok(name) => advertised = Some(name),
                Err(e) => log!("Could not advertise the broker: {e}"),
            }
        }
    }

    llrp::spawn(node.clone(), iface.ip).map_err(|e| format!("LLRP: {e}"))?;
    let merger = Arc::new(Mutex::new(Merger::default()));
    sacn::spawn(node.clone(), merger.clone(), iface.ip).map_err(|e| format!("sACN: {e}"))?;
    if !args.no_http {
        web::spawn(&args.http, node.clone(), merger)
            .map_err(|e| format!("dashboard on {}: {e} (try --http or --no-http)", args.http))?;
    }
    for e in &lock(&node).endpoints {
        log!(
            "{}: universe {}, {} fixtures",
            e.label,
            e.universe,
            e.fixtures.len()
        );
    }

    let stop = Arc::new(AtomicBool::new(false));
    let handler_stop = stop.clone();
    ctrlc::set_handler(move || {
        log!("Stop signal received, disconnecting...");
        handler_stop.store(true, Ordering::Relaxed);
    })
    .map_err(|e| e.to_string())?;
    // A second way out, for terminals that do not pass Ctrl-C on.
    if std::io::stdin().is_terminal() {
        quit_on_q(stop.clone());
        log!("To stop: press Ctrl-C, or type q and press Enter");
    }

    let saver = save_changes(node.clone(), args.config, stop.clone());
    device::run(node, mdns.clone(), stop);
    let _ = saver.join();

    // Say goodbye so controllers do not keep a stale broker listed.
    if let Some(d) = mdns {
        if let Some(name) = advertised
            && let Ok(done) = d.unregister(&name)
        {
            let _ = done.recv_timeout(Duration::from_secs(1));
        }
        let _ = d.shutdown();
    }
    log!("Stopped");
    Ok(())
}

fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
