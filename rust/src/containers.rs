//! What a wave does about containers.
//!
//! One place, so the poller does not learn about Portainer and the Portainer code does not learn
//! about services. The rules it implements are the ones the operator set:
//!
//!   * the Portainer **card** is about Portainer: reachable, and able to read Docker's socket;
//!   * the containers hang off that card as children, and each child's row is what a person reads;
//!   * one message per stop, cleared on recovery, never repeated on a timer;
//!   * nothing is hardcoded — no names, no count, no project, no endpoint id.
//!
//! If the config names no Portainer, this module does nothing at all and the card behaves exactly as
//! it did before the feature existed.

use crate::config::Config;
use crate::notify::Event;
use crate::portainer::{self, Fetch};

/// The id the card carries. It is also the id discovery offers, so a machine that added Portainer
/// from the catalog keeps one card rather than gaining a second.
pub const CARD_ID: &str = "portainer";

/// Whether a Portainer URL points at this machine.
///
/// Loopback is obvious. Anything else is checked the way the kernel would: connect a UDP socket to
/// the address and look at the source address it picks. If that equals the target, the route went to
/// ourselves. A remote host fails this every time, and it costs one syscall — no interface
/// enumeration, no hostname resolution, and no assumption that a machine has exactly one address.
pub fn is_this_machine(url: &str) -> bool {
    let host = url
        .split("://")
        .nth(1)
        .unwrap_or(url)
        .split('/')
        .next()
        .unwrap_or("")
        .trim();
    let host = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        return false;
    }
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let Ok(ip) = host.parse::<std::net::IpAddr>() else {
        return false;
    };
    if ip.is_loopback() {
        return true;
    }
    let Ok(sock) = std::net::UdpSocket::bind(("0.0.0.0", 0)) else {
        return false;
    };
    // No packet is sent: connect only asks the routing table which source it would use.
    match sock.connect((ip, 9)) {
        Ok(()) => sock.local_addr().map(|a| a.ip() == ip).unwrap_or(false),
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------------------------
// Grants
//
// A destructive action needs the dashboard password again, sixty seconds earlier than it was
// entered. That is what makes a stray tap awkward and what closes the CSRF hole for these verbs: an
// attacker's page can make the browser POST, but it cannot supply the password.
//
// A grant is bound to one container and one action, is consumed by its first use whatever the
// outcome, and expires on its own.

/// Sixty seconds, and one use.
pub const GRANT_TTL_SECONDS: u64 = 60;

struct Grant {
    token: String,
    container: String,
    action: String,
    expires: std::time::Instant,
}

static GRANTS: std::sync::Mutex<Vec<Grant>> = std::sync::Mutex::new(Vec::new());

/// Hand out a grant. The caller has already checked the password.
pub fn issue_grant(container: &str, action: &str) -> Option<String> {
    let bytes = crate::auth::random_bytes(24)?;
    let token = crate::auth::hex(&bytes);
    let mut guard = GRANTS.lock().ok()?;
    // Expired grants are dropped on the way in rather than on a timer: the list is tiny and this is
    // the only moment it can grow.
    guard.retain(|g| g.expires > std::time::Instant::now());
    guard.push(Grant {
        token: token.clone(),
        container: container.to_string(),
        action: action.to_string(),
        expires: std::time::Instant::now() + std::time::Duration::from_secs(GRANT_TTL_SECONDS),
    });
    Some(token)
}

/// Spend a grant. True only for the exact container and action it was issued for, once.
pub fn consume_grant(token: &str, container: &str, action: &str) -> bool {
    let Ok(mut guard) = GRANTS.lock() else {
        return false;
    };
    let now = std::time::Instant::now();
    let Some(pos) = guard.iter().position(|g| {
        g.token == token && g.container == container && g.action == action && g.expires > now
    }) else {
        return false;
    };
    guard.remove(pos);
    true
}

/// Run the container half of a wave.
///
/// `baseline` is true on the first listing of this process: what it records is history, not news.
pub fn wave(
    cfg: &Config,
    rows: &mut Vec<serde_json::Value>,
    baseline: bool,
    stamp: i64,
    dashboard_url: &str,
) -> Vec<Event> {
    let Some(pa) = cfg.portainer.as_ref() else {
        return Vec::new();
    };

    let answer = match pa.token_file.as_deref() {
        Some(path) => match portainer::read_token(path) {
            Ok(token) => portainer::fetch(&pa.url, &token),
            Err(e) => Fetch::Refused(e),
        },
        None => Fetch::Refused("no Portainer key file is configured".into()),
    };

    let (status, detail) = answer.card();
    // Loaded before the rows are built, so a child can carry its own pin and `may exit` state: the
    // toggles live on the row, and a toggle that is not in the payload cannot be drawn.
    let known = crate::db::load_containers(&cfg.db_path, &cfg.node_id);
    let children: Vec<serde_json::Value> = answer
        .containers()
        .iter()
        .map(|c| {
            let row = known.get(&c.name);
            serde_json::json!({
                "name": c.name,
                "status": if c.is_running() { "up" } else { "down" },
                "detail": if c.image.is_empty() { c.state.clone() } else { format!("{} · {}", c.image, c.state) },
                "image": c.image.clone(),
                "state": c.state,
                "pinned": row.map(|r| r.pinned).unwrap_or(false),
                "may_exit": row.map(|r| r.may_exit).unwrap_or(false),
                "intentional": row.map(|r| r.intentional).unwrap_or(false),
                "error": row.map(|r| r.last_error.clone()).unwrap_or_default(),
                "label": row.map(|r| r.label.clone()).unwrap_or_default(),
            })
        })
        .collect();

    // The card itself: the catalog's Portainer entry when the operator added it, otherwise one we
    // make so a configured key is never silent.
    match rows.iter_mut().find(|r| r["id"] == CARD_ID) {
        Some(row) => {
            // The probe's detail already carries the certificate countdown for an https card. Keeping
            // it and appending the container summary is the difference between one line that answers
            // two questions and a line that silently drops one of them.
            let existing = row["detail"].as_str().unwrap_or("").to_string();
            let cert = existing.split('·').next().unwrap_or("").trim();
            let merged = if cert.starts_with("Cert Expires") {
                format!("{cert} · {detail}")
            } else {
                detail.clone()
            };
            row["status"] = serde_json::json!(status);
            row["detail"] = serde_json::json!(crate::probes::clip(&merged));
            row["children"] = serde_json::json!(children);
        }
        None => rows.push(serde_json::json!({
            "id": CARD_ID,
            "name": "Portainer",
            "group": "Containers",
            "status": status,
            "detail": detail,
            "latency_ms": 0,
            "children": children,
        })),
    }

    // Nothing below is meaningful without a listing: with no answer there are no transitions, and
    // inventing some would be the false-alarm storm the states exist to prevent.
    let Fetch::Listing(list) = &answer else {
        return Vec::new();
    };

    let node = cfg.node_id.as_str();
    let label = if cfg.node_name.is_empty() {
        node.to_string()
    } else {
        cfg.node_name.clone()
    };
    let mut events = Vec::new();

    for c in list {
        let prev = known.get(&c.name).cloned().unwrap_or_default();
        crate::db::save_container(&cfg.db_path, node, &c.name, &c.state, "");

        if c.is_running() {
            // Recovered: the next stop is news again, and the quiet window resets.
            if prev.alerted_at != 0 {
                crate::db::set_container_alerted(&cfg.db_path, node, &c.name, 0);
            }
            continue;
        }

        if crate::alerts::container_should_alert(
            &prev.last_state,
            &c.state,
            prev.alerted_at,
            stamp,
            prev.intentional,
            prev.may_exit,
            baseline,
        ) {
            crate::db::set_container_alerted(&cfg.db_path, node, &c.name, stamp);
            events.push(crate::alerts::container_event(
                node,
                &label,
                &c.name,
                &c.state,
                &c.image,
                stamp,
                dashboard_url,
            ));
        }
    }

    // A container that no longer exists must not keep a row: its "down" would never clear.
    let live: Vec<String> = list.iter().map(|c| c.name.clone()).collect();
    crate::db::prune_containers(&cfg.db_path, node, &live);

    events
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with(url: &str, token_file: Option<&str>) -> Config {
        let mut cfg = Config::default();
        cfg.portainer = Some(crate::config::Portainer {
            url: url.to_string(),
            token_file: token_file.map(std::path::PathBuf::from),
        });
        cfg
    }

    #[test]
    fn no_config_means_no_contact_and_no_change() {
        let cfg = Config::default();
        let mut rows = vec![serde_json::json!({"id": "portainer", "status": "up", "detail": "HTTP 200"})];
        let before = rows.clone();
        let events = wave(&cfg, &mut rows, false, 1000, "http://dash");
        assert!(events.is_empty());
        assert_eq!(rows, before, "an unconfigured install must not be touched");
    }

    #[test]
    fn a_missing_key_file_is_a_refusal_not_a_crash() {
        let cfg = cfg_with("https://127.0.0.1:9", Some("/nonexistent/portainer.key"));
        let mut rows = Vec::new();
        let events = wave(&cfg, &mut rows, false, 1000, "http://dash");
        assert!(events.is_empty());
        // The card still appears, saying why, rather than vanishing.
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], "portainer");
        assert_eq!(rows[0]["status"], "unavailable");
    }
}
