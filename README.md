# RDMnet Emulator

[![Build status](https://github.com/johnhart96/RDMNet-Eumulator/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/johnhart96/RDMNet-Eumulator/actions/workflows/ci.yml?query=branch%3Amain)

**[Download for macOS, Linux or Windows](https://github.com/johnhart96/RDMNet-Eumulator/releases)**

A software DMX node for testing lighting consoles. It appears on the network as an
RDMnet (ANSI E1.33) device with several DMX ports and virtual RDM fixtures, and it
receives sACN (ANSI E1.31).

It has a web page showing what each fixture is doing (colour, intensity, pan/tilt and
strobe), where you can also set up the outputs and fixtures.

You need [Rust](https://rustup.rs) 1.88 or later. It is developed on macOS.

This is a test tool, not a certified implementation of either standard, and it is not
affiliated with or endorsed by ESTA or any manufacturer.

## Downloading a build

Download the file for your system from the [Releases page](https://github.com/johnhart96/RDMNet-Eumulator/releases).
There are builds for macOS (Apple silicon and Intel), Linux and Windows.

Every push to `main` builds these and puts them on a draft release named after the
version in `Cargo.toml`, replacing the previous draft. Drafts are visible only to the
maintainers until published. Once a version is published, raise the version number to
get a new draft.

The programs are not code-signed. On macOS, after unpacking, run
`xattr -d com.apple.quarantine rdmnet-emulator` before starting it; Windows may ask
you to confirm that you want to run it. Then run `rdmnet-emulator` with the options
below, in place of `cargo run --release --`.

## Running it

```sh
cargo run --release
```

Then open <http://127.0.0.1:8080> to see the received levels, the fixtures and any
identify requests. The terminal logs every RDM command the console sends.

To stop, press Ctrl-C, or type `q` and press Enter. Both disconnect cleanly.

RDMnet needs a **broker**. If your console provides one, the node finds it by DNS-SD.
If it does not, run one inside the emulator:

```sh
cargo run --release -- --broker
```

Other devices and controllers on the network can join that broker too.

| Option | Default | Meaning |
|---|---|---|
| `-i, --interface` | first LAN interface | Interface name or IPv4 address (`--list-interfaces`) |
| `--broker` / `--broker-port` | off / 8888 | Run a built-in broker |
| `--connect IP:PORT` | | Use this broker instead of DNS-SD |
| `--scope` | `default` | RDMnet scope; must match the console |
| `--ports` | 4 | DMX ports (RDMnet endpoints) |
| `--fixtures` | 4 | Virtual fixtures per port |
| `--universe` | 1 | Universe of port 1; later ports count up |
| `--label` | `Emulated DMX Node` | Node name |
| `--uid` | derived from this machine | RDM UID, e.g. `7ff0:00000001` |
| `--config` | `rdmnet-emulator.json` | Where the setup is saved |
| `--reset` | | Set the saved setup aside and start from these options |
| `--http` / `--no-http` | `127.0.0.1:8080` | Dashboard address |

To run a second emulator on the same machine, give it its own `--uid` and `--http`.

Each fixture shows its colour, intensity as a percentage and, for moving heads, a
pan/tilt marker (pan across, tilt up). The moving head's Extended mode has a strobe
channel: 0 is steady, 1 to 255 flashes from 1 to 10 times a second. Flashing is turned
off if your system is set to reduce motion.

## Setting up the node

On the web page you can rename the node, set each output's name and universe, disable
an output, and add, remove, rename, re-address or change the mode of its fixtures.
Connected controllers are sent the change.

Changes made on the page or by a controller are saved to `rdmnet-emulator.json` in
the folder you run from. Once that file exists it takes the place of `--ports`,
`--fixtures`, `--universe` and `--label`. Use `--reset` to start again.

The page has no password. It is only reachable from this computer unless you change
`--http`, and anyone who can reach it can change the setup.

## Simulating problems

- **Faults**: open **Faults** on a fixture and tick one or more (lamp failed to strike,
  breaker tripped, over temperature and so on). The console is sent an RDM status
  message when a fault is raised and again when it is cleared, and can ask for the
  active ones at any time. Over temperature also raises the fixture's sensor reading.
- **Fixture offline**: untick **Online**. The fixture leaves its output's responder
  list, the console is told the list has changed, and requests to it are refused.
- **Node offline**: **Take node offline** drops the broker connection without a goodbye
  and stops answering LLRP and listening to sACN until you bring it back.

Faults and offline states are not saved: restarting clears them.

## What is emulated

- **LLRP**: the console can find the node and configure its scope without a broker.
- **RPT (broker connection)**: heartbeats, reconnection, redirects, RPT status errors,
  and SET responses announced to all controllers.
- **Node parameters**: labels, identify, scope, search domain, TCP status, endpoint
  list and responders, port-to-universe patching, port mode and label, and read-only
  network interface details.
- **Fixtures**: LED pars, moving heads and dimmers with start address, personalities,
  slot descriptions, a temperature sensor, device hours, identify, factory reset and
  status messages.
- **sACN**: priority, highest-takes-precedence merge, per-address priority (`0xDD`),
  synchronisation, sequence checks and source loss. Preview data is ignored.

## Limitations

- IPv4 only.
- The number of outputs is set with `--ports` (with `--reset` once saved).
- The scope, identify states, faults and offline states are not saved.
- The node's IP settings are reported but cannot be changed.
- No sub-devices, queued messages or dynamic UIDs for fixtures.
- The built-in broker is for testing: no EPT clients and no failover.
- The UIDs use ESTA's prototyping manufacturer ID, `7ff0`.

## If the console does not see the node

- Check the interface in the first log line is the one on the lighting network.
- Check the scope matches.
- Allow the program through the firewall, and on macOS under
  System Settings > Privacy & Security > Local Network.
- Two emulators on one machine may not find each other by DNS-SD; use `--connect`.

## Tests

```sh
cargo test
```

## Licence

Copyright 2026 John Hart. Licensed under the [Apache License 2.0](LICENSE).
