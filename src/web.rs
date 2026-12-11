//! A local web page showing what the node is receiving.

use crate::node::{Fixture, MODELS, Node};
use crate::sacn::Merger;
use crate::setup::Edit;
use crate::status::FAULTS;
use crate::{lock, log};
use serde_json::{Value, json};
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use tiny_http::Method;

const PAGE: &str = include_str!("dashboard.html");

fn fixture_json(f: &Fixture, levels: &[u8; 512]) -> Value {
    let mut channels = serde_json::Map::new();
    let start = f.address as usize - 1;
    for (i, slot) in f.mode().slots.iter().enumerate() {
        if let Some(&v) = levels.get(start + i) {
            channels.insert(slot.name.into(), v.into());
        }
    }
    json!({
        "uid": f.uid.to_string(),
        "label": f.label,
        "model": f.model.name,
        "mode": f.mode().name,
        "personality": f.personality,
        "modes": f.model.personalities.iter().map(|p| p.name).collect::<Vec<_>>(),
        "address": f.address,
        "footprint": f.footprint(),
        "identify": f.identify,
        "online": f.online,
        "faults": f.faults.iter().map(|x| x.key).collect::<Vec<_>>(),
        "channels": channels,
    })
}

pub fn state(node: &Node, merger: &Merger) -> Value {
    let ports: Vec<Value> = node
        .endpoints
        .iter()
        .map(|e| {
            let levels = if node.online && e.enabled {
                merger.levels(e.universe)
            } else {
                [0; 512]
            };
            let sources: Vec<Value> = merger
                .sources(e.universe)
                .iter()
                .map(|s| {
                    json!({
                        "name": s.name,
                        "priority": s.priority,
                        "perAddress": s.per_address,
                        "packets": s.packets,
                    })
                })
                .collect();
            json!({
                "id": e.id,
                "label": e.label,
                "universe": e.universe,
                "enabled": e.enabled,
                "identify": e.identify,
                "sources": sources,
                "levels": levels.to_vec(),
                "fixtures": e.fixtures.iter().map(|f| fixture_json(f, &levels)).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({
        "label": node.label,
        "uid": node.uid.to_string(),
        "scope": node.scope,
        "broker": node.comms.broker.map(|a| a.to_string()),
        "identify": node.identify,
        "online": node.online,
        "faultTypes": FAULTS
            .iter()
            .map(|x| json!({ "key": x.key, "name": x.name, "severity": x.severity_name() }))
            .collect::<Vec<_>>(),
        "models": MODELS.iter().map(|m| m.name).collect::<Vec<_>>(),
        "ports": ports,
    })
}

/// Largest edit request accepted.
const MAX_BODY: u64 = 16 * 1024;

fn header<'a>(request: &'a tiny_http::Request, name: &'static str) -> Option<&'a str> {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str())
}

/// Refuse requests addressed to a host name, which is how another website could
/// point a browser at this server (DNS rebinding).
fn trusted_host(host: &str) -> bool {
    host.parse::<IpAddr>().is_ok()
        || host.parse::<SocketAddr>().is_ok()
        || host.split(':').next() == Some("localhost")
}

/// Edits must come from this page. Browsers send `Origin` on cross-site posts, and
/// cannot send a JSON content type across sites without permission we never give.
fn same_origin(content_type: Option<&str>, origin: Option<&str>, host: &str) -> bool {
    content_type.is_some_and(|c| c.starts_with("application/json"))
        && origin.is_none_or(|o| o.strip_prefix("http://") == Some(host))
}

fn apply(request: &mut tiny_http::Request, node: &Mutex<Node>) -> Result<(), String> {
    let mut body = String::new();
    request
        .as_reader()
        .take(MAX_BODY)
        .read_to_string(&mut body)
        .map_err(|e| e.to_string())?;
    let edit: Edit = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    let described = format!("{edit:?}");
    lock(node).edit(edit)?;
    log!("Dashboard: {described}");
    Ok(())
}

pub fn spawn(
    address: &str,
    node: Arc<Mutex<Node>>,
    merger: Arc<Mutex<Merger>>,
) -> Result<(), String> {
    let server = tiny_http::Server::http(address).map_err(|e| e.to_string())?;
    log!("Dashboard: http://{address}");
    std::thread::spawn(move || {
        for mut request in server.incoming_requests() {
            let host = header(&request, "Host").unwrap_or_default().to_string();
            if !trusted_host(&host) {
                let _ = request.respond(tiny_http::Response::empty(403));
                continue;
            }
            let (status, body, kind) = match (request.method(), request.url()) {
                (Method::Get, "/") => (200, PAGE.to_string(), "text/html; charset=utf-8"),
                (Method::Get, "/state.json") => {
                    let body = state(&lock(&node), &lock(&merger)).to_string();
                    (200, body, "application/json")
                }
                (Method::Post, "/edit") => {
                    if !same_origin(
                        header(&request, "Content-Type"),
                        header(&request, "Origin"),
                        &host,
                    ) {
                        let _ = request.respond(tiny_http::Response::empty(403));
                        continue;
                    }
                    match apply(&mut request, &node) {
                        Ok(()) => (200, "{}".to_string(), "application/json"),
                        Err(e) => (400, json!({ "error": e }).to_string(), "application/json"),
                    }
                }
                _ => {
                    let _ = request.respond(tiny_http::Response::empty(404));
                    continue;
                }
            };
            let content_type = tiny_http::Header::from_bytes("Content-Type", kind)
                .expect("static header is valid");
            let response = tiny_http::Response::from_string(body)
                .with_status_code(status)
                .with_header(content_type);
            let _ = request.respond(response);
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_this_page_may_edit() {
        let host = "127.0.0.1:8080";
        let json = Some("application/json");
        assert!(trusted_host(host) && trusted_host("localhost:8080"));
        assert!(!trusted_host("evil.example:8080"));
        assert!(same_origin(json, Some("http://127.0.0.1:8080"), host));
        assert!(!same_origin(json, Some("http://evil.example"), host));
        assert!(!same_origin(Some("text/plain"), None, host));
    }
}
