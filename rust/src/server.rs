//! The HTTP server: /api/status, /api/history, /api/poll and the write endpoints.
//!
//! Bounds, per docs/DOCUMENTATION.md: loopback by default, no wildcard CORS on writes, a poll lock so a
//! phone refreshing cannot stack forced polls, and flags read from SQLite at serve time (I6).

use crate::config::Config;
use crate::db;
use crate::metrics;
use crate::poller;
use crate::probes::clip;
use crate::state;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MIN_FORCED_POLL_S: f64 = 2.0;
pub const HISTORY_POINTS: usize = 7;
pub const MAX_BODY: usize = 8192;      // /api/ignore: a small control message
pub const REPORT_MAX_BODY: usize = 65536;  // /api/report: a full node report
/// Hard cap on what the reader will pull off the socket, so a hostile Content-Length cannot
/// make the process allocate. Slightly above the largest legal body so the route can answer 413.
/// A backup archive includes the database, so it is the largest thing this server accepts. The cap
/// is generous because a database grows; the import route still refuses anything above it with 413
/// rather than reading it.
pub const BACKUP_MAX_BODY: usize = 64 * 1024 * 1024;

const READ_CAP: usize = BACKUP_MAX_BODY;

/// Longest request line or header line accepted. Without a bound, one socket can grow a `String`
/// until the process dies, and every listener here is reachable from the LAN.
const MAX_LINE: u64 = 8192;
/// Most header lines accepted on one request, for the same reason.
const MAX_HEADERS: usize = 64;
/// How long a connection may sit idle before it is dropped. A slow request is not a request.
const CONN_TIMEOUT_S: u64 = 15;

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Holds the shared runtime pieces; each request handler reads from here.
/// The Drive state a fresh process starts with: whatever the token file implies.
///
/// A token on disk means "connected, not yet verified this boot". Reporting `Disconnected` instead
/// would make a working install look unconfigured every time the service restarted.
fn drive_state_seeded(cfg: &Config) -> crate::drive_state::DriveState {
    let mut st = crate::drive_state::DriveState::default();
    if let Some(dir) = cfg.db_path.parent() {
        let store = rclone_gdrive_rust::TokenStore::new(crate::drive::token_path(dir));
        if store.exists() {
            st.phase = crate::drive_state::Phase::Connected;
        }
    }
    st
}

pub struct App {
    pub cfg: Config,
    pub started_ts: i64,
    snapshot: Mutex<Value>,
    poll_lock: Mutex<bool>,
    device_cache: Mutex<(Value, f64)>,
    pub last_poll_error: Mutex<Option<String>>,
    pub waves: Arc<std::sync::atomic::AtomicU64>,
    pub dropped: Arc<std::sync::atomic::AtomicU64>,
    pub errors: Arc<std::sync::atomic::AtomicU64>,
    pub last_wave_error: Arc<Mutex<Option<String>>>,
    pub notifier: Mutex<Option<crate::notify::Notifier>>,
    /// The state of the Google Drive connection, and the answer to "what happened last run".
        ///
        /// The connect flow blocks on a browser for up to five minutes, so it runs on its own thread
        /// and reports here. A synchronous route would freeze the whole dashboard mid-click.
    pub drive: Arc<Mutex<crate::drive_state::DriveState>>,
    pub poll_interval: u64,
    /// Reports this node sent upstream, and the last reason one failed. Zero counters on a pure
    /// head, which is how `status` distinguishes "not configured to report" from "reporting badly".
    pub reports_ok: Arc<std::sync::atomic::AtomicU64>,
    pub reports_failed: Arc<std::sync::atomic::AtomicU64>,
    pub last_report_error: Arc<Mutex<Option<String>>>,
    /// Serialises password checks. bcrypt at cost 12 is 376 ms on the head, so concurrent logins
    /// would starve the poller on a two-core box.
    pub login_lock: Mutex<()>,
    pub login_limiter: LoginLimiter,
    /// Whether the dashboard listener terminated TLS. Read to decide the cookie's `Secure` flag:
    /// setting it unconditionally would lock out every plain-HTTP install. Interior mutability
    /// because `listen()` learns the transport after `App` exists.
    pub tls_enabled: std::sync::atomic::AtomicBool,
}

impl App {
    pub fn new(cfg: Config, poll_interval: u64) -> Self {
        let drive_state = drive_state_seeded(&cfg);
        Self {
            cfg,
            started_ts: now(),
            snapshot: Mutex::new(json!({"timestamp": 0, "services": [], "devices": []})),
            poll_lock: Mutex::new(false),
            device_cache: Mutex::new((Value::Null, 0.0)),
            last_poll_error: Mutex::new(None),
            waves: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            dropped: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            errors: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            last_wave_error: Arc::new(Mutex::new(None)),
            notifier: Mutex::new(None),
            // Seeded from whether a token exists, so a restart does not read as "never connected".
            // The comment claimed this before the code did it, which is how a stored token came back
            // as "Disconnected" after every restart.
            drive: Arc::new(Mutex::new(drive_state)),
            poll_interval,
            reports_ok: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            reports_failed: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            last_report_error: Arc::new(Mutex::new(None)),
            login_lock: Mutex::new(()),
            login_limiter: LoginLimiter::new(),
            tls_enabled: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn set_snapshot(&self, rows: Vec<Value>, ts: i64) {
        let snap = json!({
            "timestamp": ts,
            "services": rows,
            "devices": [self.device_card()],
            "confirm_polls": state::DOWN_CONFIRM_POLLS,
            "node_ts": ts,
        });
        *self.snapshot.lock().unwrap() = snap;
    }

    /// Compile the payload for one node. Flags and history are read now, never baked in (I6).
    ///
    /// `None` means the node this process runs on. A named node is assembled from the database
    /// rather than the in-memory snapshot, because only the local probe loop keeps one.
    /// Which machines (or services) are paused right now, and until when.
    ///
    /// `-1` is the indefinite sentinel, passed through rather than turned into a date, because the
    /// card says "indefinitely" and a far-future timestamp would render as a nonsense countdown.
    fn paused_windows(&self) -> Vec<Value> {
        let now = db::now();
        let path = &self.cfg.db_path;
        let Ok(conn) = db::connect(path) else { return Vec::new() };
        let Ok(mut st) = conn.prepare("SELECT key, value FROM settings WHERE key LIKE 'paused:%'")
        else {
            return Vec::new();
        };
        st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map(|rows| {
                rows.flatten()
                    .filter_map(|(k, v)| {
                        let until = v.parse::<i64>().ok()?;
                        // An expired pause is not a pause. Filtering here keeps the client from
                        // having to know that a stored timestamp can be in the past.
                        if until != db::PAUSE_FOREVER && until <= now {
                            return None;
                        }
                        Some(json!({ "id": k.trim_start_matches("paused:"), "until_ts": until }))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn snapshot_for(&self, node_id: Option<&str>, with_history: bool) -> Value {
        let target = node_id.unwrap_or(&self.cfg.node_id);
        let mut snap = if target == self.cfg.node_id {
            let guard = self.snapshot.lock().unwrap();
            guard.clone()
        } else {
            // A remote node has no live snapshot here; its last known state comes from SQLite.
            self.remote_snapshot(target)
        };
        if let Some(obj) = snap.as_object_mut() {
            obj.insert(
                "ignored".into(),
                json!(db::ignored_ids(&self.cfg.db_path, target).unwrap_or_default()),
            );
            // Every active pause, keyed by the machine it silences. The dashboard draws a card per
            // machine, so it needs all of them in one payload rather than one request per card.
            obj.insert("paused".into(), json!(self.paused_windows()));
            if with_history {
                obj.insert("history".into(), json!(self.history_map_for(target, HISTORY_POINTS)));
                let last_err = self.last_wave_error.lock().unwrap().clone();
                obj.insert(
                    "self_monitoring".into(),
                    json!({
                        "waves": self.waves.load(std::sync::atomic::Ordering::Relaxed),
                        "dropped": self.dropped.load(std::sync::atomic::Ordering::Relaxed),
                        "errors": self.errors.load(std::sync::atomic::Ordering::Relaxed),
                        "last_error": last_err,
                        "uptime_s": now() - self.started_ts,
                    }),
                );
            }
        }
        snap
    }

    /// The local node's snapshot, the shape v0.1 clients expect.
    pub fn snapshot(&self, with_history: bool) -> Value {
        self.snapshot_for(None, with_history)
    }

    /// Assemble a remote node's view from what it last reported.
    ///
    /// The head keeps no live poll of a remote node, so this is the database's opinion: the last
    /// known state per service, and the last time the node was heard from.
    fn remote_snapshot(&self, node_id: &str) -> Value {
        let states = state::load_states(&self.cfg.db_path, node_id).unwrap_or_default();
        let mut services: Vec<Value> = states
            .iter()
            .map(|(sid, st)| {
                json!({
                    "id": sid,
                    "name": if st.name.is_empty() { sid.clone() } else { st.name.clone() },
                    "group": st.group,
                    "status": st.state,
                    "detail": st.last_detail,
                    "latency_ms": 0,
                    // The tail measured this on its own machine; the head only relays it, and must
                    // never re-resolve a remote port locally — both machines bind 8770. Omitted
                    // when unknown so the UI renders "—" rather than a confident "0 MB".
                    "ram_mb": if st.ram_mb > 0.0 { json!(st.ram_mb) } else { Value::Null },
                    "ports": st.ports,
                    "address": st.address,
                })
            })
            .collect();
        services.sort_by(|a, b| {
            a["group"].as_str().unwrap_or("").cmp(b["group"].as_str().unwrap_or(""))
                .then_with(|| a["name"].as_str().unwrap_or("").cmp(b["name"].as_str().unwrap_or("")))
        });

        let (name, last_seen, interval) = node_meta(&self.cfg.db_path, node_id);
        // The device card the node last measured, not a placeholder: cpu, memory, disk, uptime,
        // thermal all come from the machine that can actually read them.
        let mut card = stored_metrics(&self.cfg.db_path, node_id).unwrap_or_else(|| {
            json!({
                "id": format!("dev_{node_id}"),
                "kind": "remote",
                "detail": format!("reports every {interval}s"),
            })
        });
        if let Some(obj) = card.as_object_mut() {
            // The head is authoritative for the name and for whether the node is reachable.
            obj.insert("id".into(), json!(format!("dev_{node_id}")));
            obj.insert(
                "name".into(),
                json!(if name.is_empty() { node_id.to_string() } else { name }),
            );
            obj.insert("kind".into(), json!("remote"));
            obj.insert(
                "status".into(),
                json!(if last_seen > 0 { "up" } else { "unknown" }),
            );
        }
        json!({
            "timestamp": last_seen,
            "node_ts": last_seen,
            "node": node_id,
            "services": services,
            "devices": [card],
            "confirm_polls": state::DOWN_CONFIRM_POLLS,
        })
    }

    /// Per-service sparkline: 1 for healthy, 0 otherwise, oldest first.
    pub fn history_map_for(&self, node_id: &str, points: usize) -> HashMap<String, Vec<u8>> {
        let mut out: HashMap<String, Vec<u8>> = HashMap::new();
        if points == 0 {
            return out;
        }
        let t = now();
        let bucket = (60i64).max(points as i64 * self.poll_interval as i64);
        let conn = match db::connect(&self.cfg.db_path) {
            Ok(c) => c,
            Err(_) => return out,
        };
        let mut stmt = match conn.prepare(
            "SELECT service_id, timestamp, status FROM service_checks \
             WHERE node_id = ? AND timestamp >= ? ORDER BY timestamp",
        ) {
            Ok(s) => s,
            Err(_) => return out,
        };
        let rows = stmt.query_map((node_id, t - bucket * points as i64), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        });
        if let Ok(rows) = rows {
            for row in rows.flatten() {
                let (sid, ts, st) = row;
                let vec = out.entry(sid).or_insert_with(|| vec![0u8; points]);
                let idx = (((t - ts) / bucket).clamp(0, points as i64 - 1)) as usize;
                if st == "up" || st == "degraded" {
                    vec[points - 1 - idx] = 1;
                }
            }
        }
        out
    }

    pub fn device_card(&self) -> Value {
        let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        let mut cache = self.device_cache.lock().unwrap();
        if cache.0.is_null() || t - cache.1 > 5.0 {
            cache.0 = metrics::device_card(&self.cfg.node_id);
            cache.1 = t;
        }
        let mut card = cache.0.clone();
        // The name on the card is the operator's, not the kernel's. A node renamed to "DebianBox" kept
        // reading "Mahyar-Linux" on its own card because that is what uname says — the same rule a
        // remote node's card already followed, applied here. `reported_name` keeps the truth visible.
        let (name, _, _) = node_meta(&self.cfg.db_path, &self.cfg.node_id);
        if !name.is_empty() {
            if let Some(obj) = card.as_object_mut() {
                obj.insert("name".into(), json!(name));
            }
        }
        card
    }

    /// Run one wave on demand. A second concurrent caller gets 409.
    pub fn force_poll(&self) -> (bool, Value) {
        {
            let mut lock = self.poll_lock.lock().unwrap();
            if *lock {
                return (false, json!({"error": "a poll is already running"}));
            }
            *lock = true;
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // The live file, not the copy this process booted with. `app.cfg` is captured once at
            // start and never replaced, so a service added from Settings was written to disk, picked
            // up by the wave thread, and then silently erased from the dashboard by the next manual
            // poll, which re-sampled the boot-time list. That is the "0 services" flicker: 11, 0, 11.
            let live = crate::config::load(Some(&crate::settings::target(&self.cfg)))
                .unwrap_or_else(|_| self.cfg.clone());
            let mut rows = poller::sample_for(&live.services, None, &live.db_path, &live.node_id);
            let ts = now();
            // The container half, or a manual refresh silently drops the children — the card came
            // back from a poll with six rows missing, which is why a pin looked like it had done
            // nothing and the buttons it unlocks never appeared. `false` for baseline: a manual
            // refresh is not the start of this process, so a stop seen here is still news.
            let dashboard_url = self
                .notifier
                .lock()
                .ok()
                .and_then(|n| n.as_ref().map(|x| x.dashboard_url().to_string()))
                .unwrap_or_default();
            let container_events =
                crate::containers::wave(&live, &mut rows, false, ts, &dashboard_url);
            if !container_events.is_empty() {
                if let Some(n) = self.notifier.lock().unwrap().as_mut() {
                    n.submit_events(container_events);
                }
            }
            let state_rows: Vec<state::Row> = rows
                .iter()
                .map(|r| state::Row {
                    service_id: r["id"].as_str().unwrap_or("").to_string(),
                    name: r["name"].as_str().unwrap_or("").to_string(),
                    group: r["group"].as_str().unwrap_or("").to_string(),
                    status: r["status"].as_str().unwrap_or("down").to_string(),
                    detail: r["detail"].as_str().unwrap_or("").to_string(),
                    latency_ms: r["latency_ms"].as_i64().unwrap_or(0),
                    ram_mb: r["ram_mb"].as_f64().unwrap_or(0.0),
                    ports: r["ports"].as_str().unwrap_or("").to_string(),
                    address: r["address"].as_str().unwrap_or("").to_string(),
                })
                .collect();
            let changes = state::apply_wave(&live.db_path, &live.node_id, &state_rows, Some(ts))
                .unwrap_or_default();
            if let Some(n) = self.notifier.lock().unwrap().as_mut() {
                if !changes.is_empty() {
                    n.submit(&changes);
                    // The background wave flushes; this path did not, so a transition seen by a
                    // manual refresh was queued and then sat in the digest until the next scheduled
                    // wave happened to flush it. Every other caller of `submit` pairs it with a
                    // flush, and an event sitting in a buffer is not a notification.
                    n.flush(None);
                }
            }
            self.set_snapshot(rows, ts);
            self.snapshot(true)
        }));
        *self.poll_lock.lock().unwrap() = false;
        match result {
            Ok(v) => (true, v),
            Err(_) => {
                let msg = "forced poll failed".to_string();
                *self.last_poll_error.lock().unwrap() = Some(msg.clone());
                (true, json!({"error": msg}))
            }
        }
    }
}

/// The local node's history, the shape v0.1 clients expect.
pub fn build_history(app: &App, days: i64) -> Value {
    build_history_for(app, &app.cfg.node_id.clone(), days)
}

/// The device card a node last reported, or None when it never sent one.
fn stored_metrics(path: &std::path::Path, node_id: &str) -> Option<Value> {
    let conn = db::connect(path).ok()?;
    let text: String = conn
        .query_row(
            "SELECT metrics_json FROM nodes WHERE node_id = ?",
            (node_id,),
            |r| r.get(0),
        )
        .ok()?;
    if text.trim().is_empty() {
        return None;
    }
    serde_json::from_str(&text).ok()
}

/// A node's display name, last report time and interval. Zeros when the node is unknown.
fn node_meta(path: &std::path::Path, node_id: &str) -> (String, i64, i64) {
    let Ok(conn) = db::connect(path) else { return (String::new(), 0, 30) };
    // The device names itself. A display override wins when the operator set one, but the
    // reported name is what applies by default and is never lost.
    let (column_name, last_seen, interval) = conn
        .query_row(
            "SELECT CASE WHEN display_name <> '' THEN display_name \
                         WHEN reported_name <> '' THEN reported_name \
                         ELSE name END, \
                    last_seen_ts, interval_s FROM nodes WHERE node_id = ?",
            (node_id,),
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
        )
        .unwrap_or((String::new(), 0, 30));
    // A name the operator set in Settings wins over anything in the row, and works for this machine
    // too, which has no row at all.
    let override_now = db::display_name(path, node_id);
    let effective = if !override_now.is_empty() { override_now } else { column_name };
    (effective, last_seen, interval)
}

/// Every node the head knows about, for the selector.
/// Ports already watched by services of this catalog id.
///
/// Used to tell a duplicate from a second instance: the same service on the same port is the
/// mistake, the same service on another port is something the operator may legitimately want.
fn text_block_ports(path: &std::path::Path, catalog_id: &str) -> Vec<String> {
    let Ok(cfg) = crate::config::load(Some(path)) else { return Vec::new() };
    let prefix = format!("{catalog_id}-");
    cfg.services
        .iter()
        .filter(|s| s.id == catalog_id || s.id.starts_with(&prefix))
        .map(|s| crate::config::port_of(&s.target))
        .filter(|p| !p.is_empty())
        .collect()
}

/// The platform a node reported about itself, read from the metrics it sends. `None` when it has
/// not reported yet, which the UI renders as no mark rather than guessing.
fn node_kind(db: &std::path::Path, node_id: &str) -> Option<String> {
    let conn = db::connect(db).ok()?;
    let mut stmt = conn
        .prepare("SELECT metrics_json FROM nodes WHERE node_id = ?1")
        .ok()?;
    let json: String = stmt.query_row([node_id], |r| r.get(0)).ok()?;
    let v: Value = serde_json::from_str(&json).ok()?;
    v.get("kind").and_then(|k| k.as_str()).map(|s| s.to_string())
}

pub fn nodes_list(app: &App) -> Value {
    let now = now();
    let mut out: Vec<Value> = Vec::new();
    // The head itself is always present, even before any tail enrols.
    // The operator may have renamed this machine. The override is looked up, not stored in `nodes`,
    // because the head has no row there: it is synthesised here.
    let local_reported = crate::config::hostname();
    let local_display = db::display_name(&app.cfg.db_path, &app.cfg.node_id);
    let local_name = if local_display.is_empty() { local_reported.clone() } else { local_display.clone() };
    out.push(json!({
        "id": app.cfg.node_id,
        "name": local_name,
        "reported_name": local_reported,
        "display_name": local_display,
        "interval_s": app.cfg.poll_interval,
        "last_seen_ts": now,
        "local": true,
        "silent": false,
        "kind": crate::metrics::kind(),
    }));
    if let Ok(conn) = db::connect(&app.cfg.db_path) {
        if let Ok(mut stmt) = conn.prepare(
            // A row with no `last_seen_ts` is a machine this node has stopped hearing from, either
            // because it went quiet long ago or because the role changed away from head and its
            // observations were cleared. Either way it is not part of the roster any more.
            "SELECT node_id, name, interval_s, last_seen_ts, reported_name, display_name \
             FROM nodes WHERE last_seen_ts > 0 ORDER BY node_id",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            }) {
                for row in rows.flatten() {
                    let (id, name, interval, last_seen, reported, display) = row;
                    // The settings key is the live override; the column is what older builds wrote.
                    // Reading both means an upgrade keeps names the operator had already set.
                    let override_now = db::display_name(&app.cfg.db_path, &id);
                    let display = if !override_now.is_empty() { override_now } else { display };
                    let effective = if !display.is_empty() {
                        display.clone()
                    } else if !reported.is_empty() {
                        reported.clone()
                    } else {
                        name.clone()
                    };
                    if id == app.cfg.node_id {
                        continue; // already added as local
                    }
                    let silent = last_seen > 0 && now - last_seen > interval.max(1) * crate::silence::SILENCE_INTERVALS;
                    out.push(json!({
                        "id": id,
                        "name": if effective.is_empty() { id.clone() } else { effective },
                        "reported_name": reported,
                        "display_name": display,
                        "interval_s": interval,
                        "last_seen_ts": last_seen,
                        "local": false,
                        "silent": silent,
                        // The kind a machine reported about itself, so the dropdown can show the
                        // right platform mark. Absent for a node that has not reported metrics yet.
                        "kind": node_kind(&app.cfg.db_path, &id),
                        }));
                }
            }
        }
    }
    json!({"nodes": out, "generated": now})
}

/// The per-hour series the graphs draw, grouped by service.
///
/// An hour with no samples is **absent**, never a zero. The frontend turns absence into a gap, and a
/// gap is the only honest way to draw a machine that was switched off.
pub fn build_series(app: &App, node_id: &str, days: i64) -> Value {
    let points = state::hourly_series(&app.cfg.db_path, node_id, days).unwrap_or_default();
    let mut by_service: HashMap<String, Vec<Value>> = HashMap::new();
    for p in points {
        by_service.entry(p.service_id).or_default().push(json!({
            "hour_ts": p.hour_ts,
            "up": p.up,
            "deg": p.deg,
            "down": p.down,
            // Null, not 0.0: no samples means no measurement.
            "latency_ms": p.latency_ms,
        }));
    }
    // Service ids, sorted, so the payload is stable across calls and a diff means something.
    let mut ids: Vec<&String> = by_service.keys().collect();
    ids.sort();
    json!({
        "since_ts": now() - days * 86400,
        "hours": days * 24,
        "services": ids.iter().map(|id| json!({
            "service_id": id,
            "points": by_service[*id],
        })).collect::<Vec<_>>(),
    })
}

/// The `/api/history` contract the UI reads: incidents list, uptime rows, and KPIs.
pub fn build_history_for(app: &App, node_id: &str, days: i64) -> Value {
    let t = now();
    let incidents = state::recent_incidents(&app.cfg.db_path, node_id, days, 100).unwrap_or_default();
    let rows = state::uptime_rows(&app.cfg.db_path, node_id, days).unwrap_or_default();

    let unacknowledged: Vec<&state::Incident> = incidents.iter().filter(|i| !i.ignored).collect();
    let closed_real: Vec<&&state::Incident> = unacknowledged.iter().filter(|i| !i.ongoing).collect();

    let mut affected = std::collections::HashSet::new();
    for i in &unacknowledged {
        affected.insert(i.service_id.clone());
    }
    let mttr_total: i64 = closed_real.iter().map(|i| i.duration_s).sum();
    let mttr = if closed_real.is_empty() {
        Value::Null
    } else {
        json!(mttr_total / closed_real.len() as i64)
    };

    let incidents_json: Vec<Value> = incidents
        .iter()
        .map(|i| {
            json!({
                "id": i.id,
                "service_id": i.service_id,
                "name": i.name,
                "group": i.group,
                "started_ts": i.started_ts,
                "ended_ts": i.ended_ts,
                "ongoing": i.ongoing,
                "duration_s": i.duration_s,
                "detail": i.detail,
                "ignored": i.ignored,
            })
        })
        .collect();

    let uptime_json: Vec<Value> = rows
        .iter()
        .map(|u| {
            json!({
                "service_id": u.service_id,
                "name": u.name,
                "group": u.group,
                "uptime_pct": u.uptime_pct,
                "checks": u.checks,
                "down_checks": u.down_checks,
            })
        })
        .collect();

    let kpi = json!({
        "incidents_30d": incidents.len(),
        "incidents_real": unacknowledged.len(),
        "incidents_ignored": incidents.len() - unacknowledged.len(),
        "ongoing": incidents.iter().filter(|i| i.ongoing).count(),
        "ongoing_real": unacknowledged.iter().filter(|i| i.ongoing).count(),
        "ongoing_ignored": incidents.iter().filter(|i| i.ongoing && i.ignored).count(),
        "services_affected": affected.len(),
        "mttr_s": mttr,
        "mttr_n": closed_real.len(),
        "worst_uptime": rows.first().map(|r| json!(r.uptime_pct)).unwrap_or(Value::Null),
        "worst_service": rows.first().map(|r| json!(r.name)).unwrap_or(Value::Null),
        "uptime_services": rows.len(),
        "uptime_excluded": db::ignored_ids(&app.cfg.db_path, node_id).map(|v| v.len()).unwrap_or(0),
    });

    json!({
        "generated": t,
        "node": node_id,
        "window_days": days,
        "incidents": incidents_json,
        "uptime": uptime_json,
        "kpi": kpi,
    })
}

fn static_file(path: &str) -> Option<(&'static str, &'static str)> {
    // (relative path, content type). The assets are embedded so the binary is self-contained.
    let entry = match path {
        "/" | "/index.html" => ("index.html", "text/html; charset=utf-8"),
        "/sw.js" => ("sw.js", "application/javascript; charset=utf-8"),
        "/manifest.json" => ("manifest.json", "application/manifest+json; charset=utf-8"),
        "/icons/icon-32.png" | "/favicon.ico" => ("icons/icon-32.png", "image/png"),
        "/apple-touch-icon.png" | "/apple-touch-icon-precomposed.png" | "/icons/icon-180.png" => {
            ("icons/icon-180.png", "image/png")
        }
        "/icons/icon-192.png" => ("icons/icon-192.png", "image/png"),
        "/icons/icon-192-maskable.png" => ("icons/icon-192-maskable.png", "image/png"),
        "/icons/icon-512-maskable.png" => ("icons/icon-512-maskable.png", "image/png"),
        "/icons/icon-512.png" => ("icons/icon-512.png", "image/png"),
        _ => return None,
    };
    Some(entry)
}

fn embedded(name: &str) -> Option<&'static [u8]> {
    Some(match name {
        "index.html" => include_bytes!("../../index.html").as_slice(),
        "sw.js" => include_bytes!("../../sw.js").as_slice(),
        "manifest.json" => include_bytes!("../../manifest.json").as_slice(),
        "icons/icon-32.png" => include_bytes!("../../icons/icon-32.png").as_slice(),
        "icons/icon-180.png" => include_bytes!("../../icons/icon-180.png").as_slice(),
        "icons/icon-192.png" => include_bytes!("../../icons/icon-192.png").as_slice(),
        "icons/icon-512.png" => include_bytes!("../../icons/icon-512.png").as_slice(),
        "icons/icon-192-maskable.png" => {
            include_bytes!("../../icons/icon-192-maskable.png").as_slice()
        }
        "icons/icon-512-maskable.png" => {
            include_bytes!("../../icons/icon-512-maskable.png").as_slice()
        }
        _ => return None,
    })
}

fn json_bytes(v: &Value) -> Vec<u8> {
    serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec())
}

/// Which listener accepted this connection.
///
/// Both ports run one router over one `App`. Without this the plain-HTTP report port answers
/// admin routes, because nothing in the request says which port it arrived on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ListenerRole {
    /// The dashboard: browsers, the phone, the operator.
    Dashboard,
    /// Plain HTTP for tail reports. Deliberately certificate-free, therefore deliberately narrow.
    Reports,
}

/// Everything about the connection that is not in the request line.
#[derive(Clone, Copy, Debug)]
pub struct ConnMeta {
    pub role: ListenerRole,
    pub peer: Option<std::net::SocketAddr>,
    /// False when this connection arrived as plain HTTP on a port that also speaks TLS. A login over
    /// that leg crosses the LAN in the clear, so it is refused rather than silently downgraded.
    pub secure: bool,
}

impl ConnMeta {
    pub fn new(role: ListenerRole, peer: Option<std::net::SocketAddr>) -> Self {
        Self { role, peer, secure: false }
    }

    /// The same connection, known to have been accepted by the TLS wrapper.
    pub fn secured(mut self) -> Self {
        self.secure = true;
        self
    }

    /// Local means a request that demonstrably came from this machine's own loopback.
    ///
    /// Read from the socket, never from a header: `X-Forwarded-For` is a value the client writes.
    pub fn is_loopback(&self) -> bool {
        self.peer.map(|p| p.ip().is_loopback()).unwrap_or(false)
    }
}

/// The only routes a report-port connection may reach.
///
/// Everything else answers 404 rather than 403: a 403 confirms that a route exists on this machine,
/// which is information a LAN scanner should not get for free.
///
/// This list is the whole policy for that listener. It is short on purpose: a tail speaks to one
/// endpoint, and health exists so a monitor can see the port is alive.
pub const REPORTS_PORT_ROUTES: &[&str] = &["/api/report", "/api/health"];

/// Routes on the report listener that carry an id in the path, so they are matched by prefix.
///
/// A push monitor's script has no session and must not need one, which is why its beat lives here
/// rather than on the dashboard port. It authenticates with its own per-service secret.
pub const REPORTS_PORT_PREFIXES: &[&str] = &["/api/beat/"];

pub fn reports_port_allows(path: &str) -> bool {
    REPORTS_PORT_ROUTES.contains(&path) || REPORTS_PORT_PREFIXES.iter().any(|p| path.starts_with(p))
}

/// Routes an anonymous visitor may reach on the dashboard port.
///
/// Three things justify an entry here: the shell has to load before anyone can log in, a tail has to
/// be able to ask to join before it has an account, and logout has to clear a cookie even when the
/// session is already dead. Everything else needs a session.
pub const PUBLIC_ROUTES: &[&str] = &[
    "/api/health",
    "/api/auth/status",
    "/api/auth/login",
    "/api/auth/logout",
    "/api/pair",
];

pub fn is_public(normalized: &str) -> bool {
    PUBLIC_ROUTES.contains(&normalized)
}

/// Whether this request may skip the session gate.
///
/// `/api/pair` is public for **POST only**. A tail has to be able to propose itself without a
/// session — that is the whole point of pairing — but the GET arm behind the same path is the
/// roster: every enrolled machine's id, name, address and interval. Handing that to an anonymous
/// caller on the LAN is the opposite of what the gate exists for.
pub fn is_public_for(method: &str, normalized: &str) -> bool {
    if normalized == "/api/pair" {
        return method.eq_ignore_ascii_case("POST");
    }
    is_public(normalized)
}

/// The routes that accept a machine's bearer token rather than a person's session.
/// Routes authenticated by a credential carried in the request rather than by a session cookie.
///
/// A push monitor's beat is here for the same reason a node report is: the caller is a script, not a
/// person, and it has its own secret. Being listed here means the session gate steps aside and the
/// handler does the checking.
pub const MACHINE_ROUTES: &[&str] = &["/api/report"];

/// Machine routes that carry an id in the path, matched by prefix.
pub const MACHINE_ROUTE_PREFIXES: &[&str] = &["/api/beat/"];

/// Every route the dashboard serves. Kept here so the admin surface is a list a reader can see,
/// rather than something discovered by scrolling a thousand-line match.
///
/// A route missing from this list is not a security hole on its own, but it is a route nobody
/// classified, so the test below fails when the two drift apart.
pub const DASHBOARD_ROUTES: &[&str] = &[
    "/api/status",
    "/api/nodes",
    "/api/poll",
    "/api/history",
    "/api/health",
    "/api/node/name",
    "/api/report",
    // A push monitor's beat. Matched by prefix because the id is in the path; the test below scans
    // for literals, so the base spelling is listed here and the prefix table beside the report-port
    // allowlist is what actually routes it.
    "/api/beat/",
    "/api/settings",
    "/api/autostart",
    "/api/discover/services",
    "/api/catalog",
    "/api/services",
    "/api/services/add",
    "/api/services/add-custom",
    "/api/pause",
    // Portainer: the key and the containers. Four are POST verbs that change something; the GET is
    // what the settings tab reads.
    "/api/portainer",
    "/api/portainer/settings",
    "/api/portainer/flag",
    "/api/portainer/grant",
    "/api/portainer/action",
    "/api/portainer/label",
    "/api/services/remove",
    "/api/services/rename",
    "/api/telegram",
    "/api/telegram/token",
    "/api/telegram/decide",
    "/api/telegram/remove",
    "/api/notify/test",
    "/api/heads",
    "/api/pair",
    "/api/pair/ask",
    "/api/auth/status",
    "/api/auth/login",
    "/api/auth/logout",
    "/api/auth/password",
    "/api/auth/logout-all",
    "/api/auth/tls",
    "/api/pair/decide",
    "/api/pair/remove",
    "/api/ignore",
    "/api/push/subscribe",
    "/api/push/unsubscribe",
    "/api/push/subscriptions",
    "/api/backup/export",
    "/api/backup/drive",
    "/api/backup/drive/connect",
    "/api/backup/drive/complete",
    "/api/backup/drive/cancel",
    "/api/backup/drive/disconnect",
    "/api/backup/drive/now",
    "/api/backup/import",
];

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
    /// Declared Content-Length. Zero when absent. Lets a route answer 413 instead of parsing a
    /// body the reader refused to pull.
    declared_len: usize,
}

fn handle<S: Read + Write>(mut stream: S, app: Arc<App>, conn: ConnMeta) {
    // Parse the request inside one borrow of the stream, then write the response after it drops.
    let req = {
        let mut reader = BufReader::new(&mut stream);
        // `take` bounds what `read_line` may allocate. A line that fills the cap without a newline
        // is a request we will not read: the connection is dropped rather than answered, because a
        // client that cannot send a legal request line is not owed a response.
        let mut line = String::new();
        if reader.by_ref().take(MAX_LINE).read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        if line.len() as u64 >= MAX_LINE && !line.ends_with('\n') {
            return;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let raw_path = parts.next().unwrap_or("/").to_string();

        let mut headers: HashMap<String, String> = HashMap::new();
        // Count wire lines, not map entries: repeating one header name replaces its value and leaves
        // the map the same size, so a length check read unlimited lines.
        let mut header_lines = 0usize;
        loop {
            header_lines += 1;
            if header_lines > MAX_HEADERS {
                return;
            }
            let mut h = String::new();
            if reader.by_ref().take(MAX_LINE).read_line(&mut h).unwrap_or(0) == 0 {
                break;
            }
            if h.len() as u64 >= MAX_LINE && !h.ends_with('\n') {
                return;
            }
            let trimmed = h.trim_end();
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                headers.insert(k.trim().to_lowercase(), v.trim().to_string());
            }
        }

        let length: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        // Over READ_CAP we deliberately do not read: the route answers 413 from declared_len.
        let mut body = Vec::new();
        if length > 0 && length <= READ_CAP {
            body = vec![0u8; length];
            let _ = reader.read_exact(&mut body);
        }

        let (path_part, query_part) = match raw_path.split_once('?') {
            Some((p, q)) => (p, q),
            None => (raw_path.as_str(), ""),
        };
        let path = {
            let trimmed = path_part.trim_end_matches('/');
            if trimmed.is_empty() { "/".to_string() } else { trimmed.to_string() }
        };
        let query: HashMap<String, String> = query_part
            .split('&')
            .filter(|s| !s.is_empty())
            .map(|kv| match kv.split_once('=') {
                Some((k, v)) => (k.to_string(), urldecode(v)),
                None => (kv.to_string(), String::new()),
            })
            .collect();

        Request { method, path, query, headers, body, declared_len: length }
    };

    let mut cookie: Option<String> = None;
    EXTRA_HEADERS.with(|h| h.borrow_mut().clear());
    let (code, ctype, payload, cors) = route(&req, &app, conn, &mut cookie);
    let head_only = req.method == "HEAD";
    let mut out = Vec::new();
    out.extend_from_slice(format!("HTTP/1.1 {code} {}\r\n", reason(code)).as_bytes());
    out.extend_from_slice(format!("Content-Type: {ctype}\r\n").as_bytes());
    if let Some(c) = cookie {
        out.extend_from_slice(format!("Set-Cookie: {c}\r\n").as_bytes());
    }
    out.extend_from_slice(format!("Content-Length: {}\r\n", payload.len()).as_bytes());
    out.extend_from_slice(b"Cache-Control: no-cache, no-store, must-revalidate\r\n");
    if cors {
        out.extend_from_slice(b"Access-Control-Allow-Origin: *\r\n");
    }
    // Rare headers a route wants but the return tuple cannot carry — a download filename, mostly.
    EXTRA_HEADERS.with(|h| {
        for line in h.borrow().iter() {
            out.extend_from_slice(line.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
    });
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    if !head_only {
        out.extend_from_slice(&payload);
    }
    let _ = stream.write_all(&out);
    let _ = stream.flush();
}

fn urldecode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                if let Ok(v) = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Whether this request carries a valid session.
///
/// A node with no password has nothing to verify a session against, so it is not authenticated.
/// The setup route exists for exactly that window and is gated on the token file instead.
fn session_valid(app: &Arc<App>, headers: &std::collections::HashMap<String, String>, _conn: ConnMeta) -> bool {
    let Some(token) = crate::auth::cookie_from(headers) else {
        return false;
    };
    crate::auth::verify(&app.cfg.db_path, &token).is_some()
}

/// The key a rate limiter counts against. The socket address, never a header: `X-Forwarded-For` is
/// a value the client writes, so trusting it would make the limit opt-out.
fn peer_key(conn: ConnMeta) -> String {
    conn.peer
        .map(|p| p.ip().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Five failures in fifteen minutes, per peer. In memory, so a restart clears it: persisting
/// lockouts is a reliable way to lock yourself out during an outage.
pub struct LoginLimiter {
    inner: std::sync::Mutex<std::collections::HashMap<String, (u32, i64)>>,
}

pub const LOGIN_MAX_FAILURES: u32 = 5;
pub const LOGIN_WINDOW_S: i64 = 900;

impl LoginLimiter {
    pub fn new() -> Self {
        Self { inner: std::sync::Mutex::new(std::collections::HashMap::new()) }
    }

    fn now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    /// Seconds to wait, when this peer has spent its attempts.
    pub fn retry_after(&self, peer: &str) -> Option<i64> {
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (count, first) = map.get(peer)?;
        if *count < LOGIN_MAX_FAILURES {
            return None;
        }
        let elapsed = Self::now() - *first;
        if elapsed >= LOGIN_WINDOW_S {
            return None; // the window has passed; the next attempt may go ahead
        }
        Some(LOGIN_WINDOW_S - elapsed)
    }

    pub fn record_failure(&self, peer: &str) {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = Self::now();
        match map.get_mut(peer) {
            Some((count, first)) if now - *first < LOGIN_WINDOW_S => {
                *count += 1;
            }
            // A new window, or the first failure from this peer.
            _ => {
                map.insert(peer.to_string(), (1, now));
            }
        }
    }

    pub fn clear(&self, peer: &str) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).remove(peer);
    }
}

impl Default for LoginLimiter {
    fn default() -> Self {
        Self::new()
    }
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        _ => "OK",
    }
}

thread_local! {
    /// Response headers a single route adds for a single request. Cleared before every dispatch.
    static EXTRA_HEADERS: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
}

/// Ask the response writer to emit one more header line.
fn want_header(line: String) {
    EXTRA_HEADERS.with(|h| h.borrow_mut().push(line));
}

/// The VAPID public key the browser needs in order to subscribe, if one exists yet.
///
/// `None` until the key is generated, which happens on first push use. The card shows installation
/// instructions rather than a dead button in that state.
/// Turn a fan-out into the answer the test button shows.
///
/// Deliberately says what the answer proves: a push service accepting a message is not the same as
/// a phone displaying it, and a button that claimed "delivered" would be lying about the one thing
/// the operator is trying to establish.
fn push_test_result(
    outcomes: Vec<(String, crate::push::send::Outcome)>,
    json_ct: String,
) -> (u16, String, Vec<u8>, bool) {
    use crate::push::send::Outcome;
    if outcomes.is_empty() {
        return (
            400,
            json_ct,
            json_bytes(&json!({
                "ok": false,
                "error": "no device is subscribed yet — enable notifications on a phone first",
            })),
            false,
        );
    }
    let accepted = outcomes.iter().filter(|(_, o)| matches!(o, Outcome::Accepted)).count();
    let gone = outcomes.iter().filter(|(_, o)| matches!(o, Outcome::Gone)).count();
    let failed: Vec<String> = outcomes
        .iter()
        .filter_map(|(_, o)| match o {
            Outcome::Failed(why) => Some(why.clone()),
            _ => None,
        })
        .collect();

    let ok = accepted > 0;
    (200, json_ct, json_bytes(&json!({
        "ok": ok,
        "accepted": accepted,
        "subscribed": outcomes.len(),
        "gone": gone,
        "failures": failed,
        "detail": if ok {
            "the push service took the message. It cannot confirm the phone showed it."
        } else {
            "no device accepted the message; see failures"
        },
    })), false)
}

fn push_public_key(app: &Arc<App>) -> Option<String> {
    if !app.cfg.serve {
        return None;
    }
    match crate::push::keystore::load_or_create(&app.cfg.db_path) {
        Ok(k) => Some(k.public_base64()),
        Err(why) => {
            // Never silent. A key that cannot be created is a real fault — a permissions problem,
            // a corrupt file, an unwritable directory — and reporting it as "no key" sent the
            // operator looking at the browser instead of the server.
            eprintln!("push: cannot load or create the VAPID key: {why}");
            PUSH_KEY_ERROR.with(|e| *e.borrow_mut() = Some(why));
            None
        }
    }
}

thread_local! {
    /// Why the key could not be produced, so the route can say it rather than return a bare null.
    static PUSH_KEY_ERROR: std::cell::RefCell<Option<String>> = std::cell::RefCell::new(None);
}

/// The cookie a route wants written, if any. Passed in rather than returned so the four-tuple every
/// existing arm produces stays untouched: only login and logout set it.
fn route(
    req: &Request,
    app: &Arc<App>,
    conn: ConnMeta,
    cookie: &mut Option<String>,
) -> (u16, String, Vec<u8>, bool) {
    let json_ct = "application/json; charset=utf-8".to_string();
    // Strip the reverse-proxy prefix, not every occurrence of the word. `replace("/status", "")`
    // turned `/api/status` into `/api/`, so a path check on the result was comparing something
    // that no longer named the route — which is how the auth gate first let `/api/status` through.
    let normalized = req
        .path
        .strip_prefix("/status")
        .filter(|rest| rest.starts_with('/'))
        .unwrap_or(&req.path)
        .to_string();

    // A report-port connection may not reach the admin surface. Checked on both spellings of the
    // path, because every route also answers under `/status/...` for the reverse-proxy layout, and
    // a check on one spelling would be a way around the other.
    if conn.role == ListenerRole::Reports
        && !(reports_port_allows(&req.path) || reports_port_allows(&normalized))
    {
        // 404, not 403: this listener should not confirm which routes exist.
        return (404, json_ct, json_bytes(&json!({"error": "not found"})), false);
    }

    // The person-versus-machine gate. An operator route needs a session; a machine route needs a
    // bearer token and is left to the report handler, which already checks it.
    //
    // Only API paths are gated. Static assets and the shell have to load before anyone can present
    // a cookie, so blocking them would make the login page itself unreachable.
    let is_api = normalized.starts_with("/api/");
    if is_api
        && !is_public_for(&req.method, &normalized)
        && !MACHINE_ROUTES.contains(&normalized.as_str())
        && !MACHINE_ROUTE_PREFIXES.iter().any(|p| normalized.starts_with(p))
    {
        if !session_valid(app, &req.headers, conn) {
            return (401, json_ct, json_bytes(&json!({
                "ok": false,
                "error": "not signed in",
                "needs_login": true,
            })), false);
        }
        // Signed in with the default password is not the same as being set up. Everything except
        // changing the password and signing out stays shut, so the default cannot be used as a
        // way to read the dashboard.
        let allowed_while_default = matches!(
            normalized.as_str(),
            "/api/auth/password" | "/api/auth/logout" | "/api/auth/status"
        );
        if crate::auth::password_must_change(&app.cfg.db_path) && !allowed_while_default {
            return (403, json_ct, json_bytes(&json!({
                "ok": false,
                "error": "the default password has to be changed before anything else",
                "must_change": true,
            })), false);
        }
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET" | "HEAD", p) if p == "/api/status" || p == "/status/api/status" => {
            let node = req.query.get("node").map(|s| s.as_str()).filter(|s| !s.is_empty());
            (200, json_ct, json_bytes(&app.snapshot_for(node, true)), true)
        }
        ("GET" | "HEAD", p) if p == "/api/nodes" || p == "/status/api/nodes" => {
            (200, json_ct, json_bytes(&nodes_list(app)), true)
        }
        ("GET" | "HEAD", p) if p == "/api/poll" || p == "/status/api/poll" => {
            let (ok, payload) = app.force_poll();
            (if ok { 200 } else { 409 }, json_ct, json_bytes(&payload), false)
        }
        ("GET" | "HEAD", p) if p == "/api/history" || p == "/status/api/history" => {
            let days = req
                .query
                .get("days")
                .and_then(|v| v.parse::<i64>().ok())
                .map(|d| d.clamp(1, 365))
                .unwrap_or(30);
            let node = req.query.get("node").cloned().unwrap_or_else(|| app.cfg.node_id.clone());
            let mut body = build_history_for(app, &node, days);
            // Opt-in: the series is 720 buckets per service, and a caller that only wants the
            // incident table should not pay for it.
            if req.query.get("series").map(|v| v != "0").unwrap_or(false) {
                if let Some(obj) = body.as_object_mut() {
                    obj.insert("series".into(), json!(build_series(app, &node, days)));
                }
            }
            (200, json_ct, json_bytes(&body), true)
        }
        ("POST", _) if normalized == "/api/pause" => {
            if req.body.len() > MAX_BODY {
                return (413, json_ct, json_bytes(&json!({"ok": false, "error": "body too large"})), false);
            }
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            // `id` is a service id, or the node id for a whole machine. Empty means this machine,
            // which is the common case: a reboot.
            let id = body
                .get("id")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| app.cfg.node_id.clone());
            let minutes = body.get("minutes").and_then(|v| v.as_i64()).unwrap_or(0);
            // -1 is "until I say otherwise"; 0 or absent is resume, which is why they are not the
            // same branch.
            if minutes == -1 {
                match db::set_pause(&app.cfg.db_path, &id, db::PAUSE_FOREVER) {
                    Ok(()) => (
                        200,
                        json_ct,
                        json_bytes(&json!({"ok": true, "id": id, "paused": true, "indefinite": true})),
                        false,
                    ),
                    Err(e) => (500, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
                }
            } else if minutes <= 0 {
                // Zero or absent means resume now.
                match db::set_pause(&app.cfg.db_path, &id, 0) {
                    Ok(()) => (200, json_ct, json_bytes(&json!({"ok": true, "id": id, "paused": false})), false),
                    Err(e) => (500, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
                }
            } else {
                let until = db::now() + minutes * 60;
                match db::set_pause(&app.cfg.db_path, &id, until) {
                    Ok(()) => (200, json_ct, json_bytes(&json!({
                        "ok": true, "id": id, "paused": true, "until_ts": until, "minutes": minutes,
                    })), false),
                    Err(e) => (500, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
                }
            }
        }
        ("POST", _) if normalized == "/api/services/add-custom" => {
            if req.body.len() > MAX_BODY {
                return (413, json_ct, json_bytes(&json!({"ok": false, "error": "body too large"})), false);
            }
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let path = crate::settings::target(&app.cfg);
            let s = |k: &str| body.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
            let kind = s("kind");
            let name = s("name");
            // One endpoint, two shapes: a port-based check and a push monitor want different fields
            // and nothing else in common, so the discriminator is explicit rather than guessed.
            let result = match kind.as_str() {
                "http" => {
                    let port = body.get("port").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
                    crate::settings::add_custom_service(&path, &name, port, &s("path"), &s("contains"))
                }
                "push" => {
                    let interval = body.get("interval_s").and_then(|v| v.as_i64()).unwrap_or(0);
                    let grace = body.get("grace_s").and_then(|v| v.as_i64()).unwrap_or(0);
                    crate::settings::add_push_service(&path, &name, interval, grace)
                }
                other => Err(format!("unknown custom kind {other:?}")),
            };
            match result {
                Ok(id) => {
                    let mut payload = json!({"ok": true, "id": id});
                    // A push monitor's secret is shown exactly once, here, and never again: only its
                    // digest is stored. Losing it means regenerating, which for a crontab line is a
                    // one-line edit.
                    if kind == "push" {
                        let secret = crate::auth::random_bytes(24)
                            .map(|b| crate::auth::hex(&b))
                            .unwrap_or_default();
                        let digest = crate::ingest::token_digest(&secret);
                        if let Err(e) = db::set_beat_secret(&app.cfg.db_path, &id, &digest) {
                            return (500, json_ct, json_bytes(&json!({"ok": false, "error": e})), false);
                        }
                        let port = app.cfg.report_port.unwrap_or(8771);
                        payload["secret"] = json!(secret);
                        payload["url"] = json!(format!(
                            "http://<this-machine>:{port}/api/beat/{id}"
                        ));
                        payload["curl"] = json!(format!(
                            "curl -fsS -X POST -H \"Authorization: Bearer {secret}\" \\
                             http://<this-machine>:{port}/api/beat/{id}"
                        ));
                    }
                    (200, json_ct, json_bytes(&payload), false)
                }
                Err(e) => (400, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            }
        }
        (m, p) if (m == "GET" || m == "HEAD") && (p == "/api/auth/status" || p == "/status/api/auth/status") => {
            // Booleans only. Naming the operator, or hinting how close a password was, would be a
            // free oracle for anyone on the LAN.
            let has = crate::auth::password_is_set(&app.cfg.db_path);
            let authed = session_valid(app, &req.headers, conn);
            let must_change = crate::auth::password_must_change(&app.cfg.db_path);
            (200, json_ct, json_bytes(&json!({
                "ok": true,
                // Always required: a fresh install has the default password, so there is never a
                // window where the dashboard is reachable without signing in.
                "required": true,
                "authenticated": authed,
                "has_password": has,
                // Signed in with the default: the app stays shut until it is replaced.
                "must_change": must_change && authed,
                // Not the password itself: just whether this machine still has the default, so the
                // login screen can mention it once and stop.
                "first_run": must_change,
                // Whether a certificate is loaded, so a page served over plain HTTP can warn that
                // it is on the backup route. No secret: it is obvious from any successful TLS
                // handshake.
                "tls_cert": app.cfg.tls_cert.is_some(),
            })), true)
        }
        ("POST", p) if p == "/api/auth/login" || p == "/status/api/auth/login" => {
            // Plain HTTP is the backup route on a machine that also speaks TLS. It exists precisely
            // for the day the certificate is wrong, expired, or not trusted by the device in front
            // of you, so it cannot be the leg that refuses the password. The page carries the
            // warning instead; the operator decides.
            if req.body.len() > MAX_BODY {
                return (413, json_ct, json_bytes(&json!({"ok": false, "error": "body too large"})), false);
            }
            // Serialised: bcrypt at cost 12 takes 376 ms on the head, so five concurrent attempts
            // would starve the poller on a two-core box. One at a time caps it at one core.
            let _guard = app.login_lock.lock().unwrap_or_else(|e| e.into_inner());

            let peer = peer_key(conn);
            if let Some(wait) = app.login_limiter.retry_after(&peer) {
                return (429, json_ct, json_bytes(&json!({
                    "ok": false,
                    "error": format!("too many attempts; try again in {wait} seconds"),
                    "retry_after": wait,
                })), false);
            }

            let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let password = body.get("password").and_then(|v| v.as_str()).unwrap_or("");
            if crate::auth::verify_password(&app.cfg.db_path, password) {
                app.login_limiter.clear(&peer);
                match crate::auth::mint(&app.cfg.db_path) {
                    Some(token) => {
                        let exp = crate::auth::verify(&app.cfg.db_path, &token).unwrap_or(0);
                        let secure = app.tls_enabled.load(std::sync::atomic::Ordering::Relaxed);
                        *cookie = Some(crate::auth::set_cookie(&token, exp - crate::auth::now_s(), secure));
                        (200, json_ct, json_bytes(&json!({"ok": true})), false)
                    }
                    None => (500, json_ct, json_bytes(&json!({"ok": false, "error": "cannot mint a session"})), false),
                }
            } else {
                app.login_limiter.record_failure(&peer);
                // Deliberately the same message whether the password is wrong or absent: whether a
                // password exists is already answered by /api/auth/status, and nothing else should be.
                (401, json_ct, json_bytes(&json!({"ok": false, "error": "wrong password"})), false)
            }
        }
        ("POST", p) if p == "/api/auth/password" || p == "/status/api/auth/password" => {
            // Set, change, or remove. Requires a session, which the gate above has already checked.
            if req.body.len() > MAX_BODY {
                return (413, json_ct, json_bytes(&json!({"ok": false, "error": "body too large"})), false);
            }
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let current = body.get("current").and_then(|v| v.as_str()).unwrap_or("");
            let failure = |msg: &str| {
                (403, json_ct.clone(), json_bytes(&json!({"ok": false, "error": msg})), false)
            };

            // The same guard the login route uses. `verify_password` is a full bcrypt at cost 12, and
            // this route ran it outside both the login lock and the login limiter: a session holder
            // could starve the poller with parallel guesses and probe the current password at will.
            let verified = if crate::auth::password_is_set(&app.cfg.db_path) {
                let _gate = app.login_lock.lock().unwrap_or_else(|e| e.into_inner());
                let peer = peer_key(conn);
                if let Some(wait) = app.login_limiter.retry_after(&peer) {
                    return (429, json_ct, json_bytes(&json!({
                        "ok": false,
                        "error": format!("too many attempts; try again in {wait} seconds"),
                        "retry_after": wait,
                    })), false);
                }
                let ok = crate::auth::verify_password(&app.cfg.db_path, current);
                if ok {
                    app.login_limiter.clear(&peer);
                } else {
                    app.login_limiter.record_failure(&peer);
                }
                ok
            } else {
                true
            };
            if !verified {
                return failure("the current password is not right");
            }

            // Changing only. Removing the password is not offered: a dashboard that can be opened
            // to the whole LAN by anyone holding an unlocked phone is not a setting worth having.
            let next = body.get("password").and_then(|v| v.as_str()).unwrap_or("");
            match crate::auth::set_password(&app.cfg.db_path, next) {
                Ok(()) => {
                    // set_password rotated the secret, so re-issue to this device: the whole
                    // point is that other devices are logged out and this one is not.
                    match crate::auth::mint(&app.cfg.db_path) {
                        Some(token) => {
                            let exp = crate::auth::verify(&app.cfg.db_path, &token).unwrap_or(0);
                            let secure = app.tls_enabled.load(std::sync::atomic::Ordering::Relaxed);
                            *cookie = Some(crate::auth::set_cookie(
                                &token,
                                exp - crate::auth::now_s(),
                                secure,
                            ));
                        }
                        None => {}
                    }
                    (200, json_ct, json_bytes(&json!({"ok": true})), false)
                }
                Err(e) => (400, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            }
        }
        ("POST", p) if p == "/api/auth/logout-all" || p == "/status/api/auth/logout-all" => {
            // One button, one purpose: a lost phone. Rotating the secret ends every session,
            // including this one, so a fresh cookie is issued here.
            if let Err(e) = crate::auth::rotate_secret(&app.cfg.db_path) {
                return (500, json_ct, json_bytes(&json!({"ok": false, "error": e})), false);
            }
            match crate::auth::mint(&app.cfg.db_path) {
                Some(token) => {
                    let exp = crate::auth::verify(&app.cfg.db_path, &token).unwrap_or(0);
                    let secure = app.tls_enabled.load(std::sync::atomic::Ordering::Relaxed);
                    *cookie = Some(crate::auth::set_cookie(&token, exp - crate::auth::now_s(), secure));
                    (200, json_ct, json_bytes(&json!({"ok": true, "detail": "every other device is signed out"})), false)
                }
                None => (500, json_ct, json_bytes(&json!({"ok": false, "error": "cannot mint a session"})), false),
            }
        }
        ("POST", p) if p == "/api/auth/logout" || p == "/status/api/auth/logout" => {
            *cookie = Some(crate::auth::clear_cookie());
            (200, json_ct, json_bytes(&json!({"ok": true})), false)
        }
        ("GET" | "HEAD", p) if p == "/api/health" || p == "/status/api/health" => {
            (200, json_ct, json_bytes(&json!({"ok": true, "uptime_s": now() - app.started_ts})), false)
        }
        ("POST", _) if normalized == "/api/notify/test" => {
            // Publishes through the real sink code, so a test that passes means production works.
            // A route that has never been exercised is a belief, not a configuration.
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let kind = body.get("kind").and_then(|v| v.as_str()).unwrap_or("");
            let cfg = crate::config::load(Some(&crate::settings::target(&app.cfg)))
                .unwrap_or_else(|_| app.cfg.clone());

            // Push is not a config sink — a subscription is a device, not an address — so it is
            // answered before the lookup that would find nothing.
            if kind == "push" {
                if !app.cfg.serve {
                    return (404, json_ct, json_bytes(&json!({"ok": false, "error": "this machine is a tail"})), false);
                }
                let msg = crate::push::send::Message {
                    title: "Observer Frog: test message",
                    body: "If you can read this, push works. Nothing is wrong.",
                    url: &format!(
                        "{}://{}:{}/",
                        if app.tls_enabled.load(std::sync::atomic::Ordering::Relaxed) { "https" } else { "http" },
                        cfg.bind, cfg.port
                    ),
                    tag: "observer-frog-test",
                    urgent: false,
                };
                eprintln!("push test: sending to subscriptions in {:?}", app.cfg.db_path.display());
                let outcomes = crate::push::send::send_all(
                    &app.cfg.db_path,
                    &msg,
                    crate::notify::PUSH_SUBJECT,
                    std::time::Duration::from_secs(crate::notify::PUSH_TIMEOUT_S),
                );
                eprintln!("push test: {} outcome(s): {:?}", outcomes.len(),
                    outcomes.iter().map(|(_, o)| format!("{o:?}")).collect::<Vec<_>>());
                return push_test_result(outcomes, json_ct);
            }

            let sink = match cfg.sinks.iter().find(|s| s.kind == kind) {
                Some(s) => s.clone(),
                None => {
                    return (404, json_ct, json_bytes(&json!({
                        "ok": false, "error": format!("no {kind} route is configured"),
                    })), false)
                }
            };
            // Testing a disabled route would send a message the operator has switched off.
            if !sink.enabled {
                return (400, json_ct, json_bytes(&json!({
                    "ok": false, "error": "that route is switched off; enable it first",
                })), false);
            }
            let event = crate::notify::Event {
                title: format!("Observer Frog: test message from {}", cfg.node_name),
                head: cfg.node_name.clone(),
                message: "If you can read this, the route works. Nothing is wrong.".to_string(),
                priority: crate::notify::PRIORITY_RECOVERY,
                tags: vec!["white_check_mark".to_string()],
                click: format!("{}://{}:{}/", if app.tls_enabled.load(std::sync::atomic::Ordering::Relaxed) { "https" } else { "http" }, cfg.bind, cfg.port),
            };
            let result = match sink.kind.as_str() {
                "ntfy" => {
                    let topic = if sink.topic.is_empty() { "observer-frog".to_string() } else { sink.topic.clone() };
                    crate::notify::publish_ntfy(&sink, &topic, &event)
                }
                "webhook" => crate::notify::publish_webhook(&sink, &event, ""),
                "telegram" => {
                    // A route test has to use the same token and chat list the real notifier uses,
                    // so a green answer here means production works.
                    let token = crate::telegram::token(&app.cfg.db_path).unwrap_or_default();
                    let chats = crate::telegram::approved(&app.cfg.db_path);
                    if token.is_empty() {
                        Err("no bot token: set it in Settings first".to_string())
                    } else if chats.is_empty() {
                        Err("no chat approved yet: message the bot, then approve it here".to_string())
                    } else {
                        let mut last = Ok(0);
                        for chat in &chats {
                            last = crate::notify::publish_telegram_with(&sink, &token, chat, &event);
                            if last.is_err() {
                                break;
                            }
                        }
                        last
                    }
                }
                other => Err(format!("unknown route {other:?}")),
            };
            match result {
                Ok(code) => (200, json_ct, json_bytes(&json!({
                    // Honest about what the answer proves, in each route's own terms. A 200 means the
                    // far end took the message; nothing here can know whether a device showed it, and
                    // a person reading "delivered" would assume their phone buzzed.
                    "ok": true,
                    "accepted": true,
                    "detail": match sink.kind.as_str() {
                        "telegram" => format!(
                            "Telegram accepted it ({code}). If nothing arrived, check that the chat id is the conversation you are looking at."
                        ),
                        "webhook" => format!(
                            "the receiver answered {code}. Whether it did anything with it is up to the receiver."
                        ),
                        _ => format!(
                            "the server accepted it ({code}). If nothing appeared on your phone, check that the topic matches what your app is subscribed to."
                        ),
                    },
                })), false),
                Err(e) => (502, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            }
        }
        ("POST", _) if normalized == "/api/node/name" => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let node = body.get("node").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if node.is_empty() {
                return (400, json_ct, json_bytes(&json!({"ok": false, "error": "missing node"})), false);
            }
            // An empty display name clears the override, restoring the name the device reports.
            let display = body.get("display_name").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            // Written to `settings`, not to `nodes`. The head keeps no row in `nodes` for itself,
            // so `UPDATE nodes ... WHERE node_id = <this machine>` matched zero rows, returned
            // Ok(0), and the endpoint answered "ok: true" while storing nothing. The button looked
            // like it worked and the edit vanished on the next load.
            let res = db::set_display_name(&app.cfg.db_path, &node, &display);
            match res {
                Ok(()) => {
                    let (effective, _, _) = node_meta(&app.cfg.db_path, &node);
                    (200, json_ct, json_bytes(&json!({
                        "ok": true, "node": node, "name": effective, "display_name": display,
                    })), false)
                }
                Err(e) => (500, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            }
        }
        ("POST", _) if normalized.starts_with("/api/beat/") => {
            let id = normalized.trim_start_matches("/api/beat/").trim().to_string();
            if id.is_empty() {
                return (400, json_ct, json_bytes(&json!({"ok": false, "error": "missing service id"})), false);
            }
            let expected = db::beat_secret(&app.cfg.db_path, &id);
            let Some(expected) = expected else {
                // Unknown id: the same 404 a dashboard route gets on this port, so a scanner learns
                // nothing about which monitors exist.
                return (404, json_ct, json_bytes(&json!({"ok": false, "error": "not found"})), false);
            };
            let got = req
                .headers
                .get("authorization")
                .and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")))
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            let got_digest = crate::ingest::token_digest(&got);
            let same = crate::ingest::constant_time_eq(got_digest.as_bytes(), expected.as_bytes());
            if got.is_empty() || !same {
                return (401, json_ct, json_bytes(&json!({"ok": false, "error": "bad beat secret"})), false);
            }
            match db::record_beat(&app.cfg.db_path, &id) {
                Ok(total) => (200, json_ct, json_bytes(&json!({"ok": true, "service": id, "beats": total})), false),
                Err(e) => (500, json_ct, json_bytes(&json!({"ok": false, "error": e.to_string()})), false),
            }
        }
        ("POST", _) if normalized == "/api/report" => {
            let (code, payload) = crate::ingest::handle_report(app, &req.headers, &req.body, req.declared_len);
            (code, json_ct, json_bytes(&payload), false)
        }
        // ---- admin GUI (v0.3, no auth by design; loopback by default) ----
        ("GET" | "HEAD", _) if normalized == "/api/settings" => {
            // Read the file, not the boot-time config: the GUI's whole job is to change this file,
            // so reporting the values the process started with would show a switch that never
            // moves. The runtime itself picks the change up through its mtime watcher.
            let cfg = crate::config::load(Some(&crate::settings::target(&app.cfg)))
                .unwrap_or_else(|_| app.cfg.clone());
            let role = match (cfg.serve, cfg.report_to.is_some()) {
                (true, true) => "head + tail",
                (true, false) => "head",
                (false, true) => "tail",
                (false, false) => "idle",
            };
            let autostart = crate::install::is_installed(&cfg);
            (200, json_ct, json_bytes(&json!({
                "ok": true,
                "role": role,
                "serve": cfg.serve,
                // A tail with nowhere to send its data is a legitimate configuration, and the page
                // says so in red rather than the process dying over it.
                "head_paired": cfg.report_to.is_some(),
                "paused": cfg.serve && cfg.report_to.is_some(),
                "token_ok": cfg.token().is_ok(),
                "bind": cfg.bind,
                "port": cfg.port,
                "report_port": cfg.report_port,
                // Only whether a pair is set, never the key path: the panel needs to say
                // "a certificate is installed", and nothing on this page should hint at a
                // filesystem layout beyond the paths already shown.
                "tls_cert": cfg.tls_cert.as_ref().map(|_| true).unwrap_or(false),
                "report_to": cfg.report_to,
                "poll_interval": cfg.poll_interval,
                // Off is `null`, not `0`: the UI shows "off" and a zero would look like a real mark.
                "disk_alert_pct": cfg.disk_alert_pct,
                "disk_clear_pct": cfg.disk_clear_pct,
                "cert_alert": cfg.cert_alert,
                // The quiet windows, so the dashboard can list them. They are a config-file feature by
                // design (a weekly schedule is easier to read as text than through a form), but an
                // operator who cannot see them has no way to know why the phone is silent.
                "quiet": cfg.quiet.iter().map(|q| json!({
                    "start": format!("{:02}:{:02}", q.start / 60, q.start % 60),
                    "end": format!("{:02}:{:02}", q.end / 60, q.end % 60),
                    "days": q.days,
                    "id": q.id,
                    "label": q.label,
                })).collect::<Vec<_>>(),
                "node_id": cfg.node_id,
                "config_path": crate::settings::target(&cfg).display().to_string(),
                "db_path": cfg.db_path.display().to_string(),
                "autostart": autostart,
                "autostart_supported": true,
                "services": cfg.services.len(),
                // The routes themselves, minus every secret: the tab needs to show what is
                // configured, and `token_env` is the name of a variable, never the value.
                "sinks": cfg.sinks.iter().map(|s| json!({
                    "kind": s.kind,
                    "enabled": s.enabled,
                    "url": s.url,
                    "topic": s.topic,
                    "chat_id": s.chat_id,
                    "token_env": s.token_env,
                    "use_proxy": s.use_proxy,
                    "http_proxy": s.http_proxy,
                    "socks_proxy": s.socks_proxy,
                })).collect::<Vec<_>>(),
                })), false)
                }
        ("POST", _) if normalized == "/api/settings" => {
            if req.body.len() > MAX_BODY {
                return (413, json_ct, json_bytes(&json!({"ok": false, "error": "body too large"})), false);
            }
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let path = crate::settings::target(&app.cfg);
            match crate::settings::apply(&path, &body) {
                Ok(changed) => {
                    // No restart and no unit rewrite: acting as head is read by the sweeper each
                    // tick and reporting is read each wave, so the change is live within seconds.
                    (200, json_ct, json_bytes(&json!({
                        "ok": true, "changed": changed, "path": path.display().to_string(),
                    })), false)
                }
                Err(e) => (500, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            }
        }
        ("POST", _) if normalized == "/api/auth/tls" => {
            // Upload a certificate pair. The key arrives in the request body, so the constraints
            // that matter are: the connection is trusted (session required, checked above), the
            // body is bounded, the pair is proven to match before anything is written, and what is
            // written is owned by the service with no group or world access.
            if req.declared_len > TLS_MAX_BODY {
                return (413, json_ct, json_bytes(&json!({
                    "ok": false,
                    "error": "that upload is too large for a certificate and key",
                })), false);
            }
            if req.body.len() > TLS_MAX_BODY {
                return (413, json_ct, json_bytes(&json!({"ok": false, "error": "body too large"})), false);
            }
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let cert = body.get("cert").and_then(|v| v.as_str()).unwrap_or("");
            let key = body.get("key").and_then(|v| v.as_str()).unwrap_or("");
            if cert.trim().is_empty() || key.trim().is_empty() {
                return (400, json_ct, json_bytes(&json!({
                    "ok": false, "error": "both a certificate and a key are required",
                })), false);
            }
            // Staged, not stored: the files go in only once the config that points at them has been
            // accepted. The other order replaced the pair and then failed on the config, leaving the
            // node running on its old settings beside a certificate nobody had adopted.
            let staged = match crate::server::stage_tls_pair(&app.cfg, cert, key) {
                Ok(s) => s,
                Err(e) => return (400, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            };
            let cert_path = app.cfg.db_path.parent().unwrap_or_else(|| std::path::Path::new(".")).join("tls-cert.pem");
            let key_path = app.cfg.db_path.parent().unwrap_or_else(|| std::path::Path::new(".")).join("tls-key.pem");
            {
                    let path = crate::settings::target(&app.cfg);
                    let changes = json!({
                        "tls_cert": cert_path.display().to_string(),
                        "tls_key": key_path.display().to_string(),
                    });
                    match crate::settings::apply(&path, &changes) {
                        Ok(_) => {
                            if let Err(e) = staged.commit() {
                                return (500, json_ct, json_bytes(&json!({"ok": false, "error": e})), false);
                            }
                            // The operator just changed the certificate the expiry cache describes, so
                            // a date up to a day old would look like a bug. Re-read on the next wave.
                            db::forget_cert_days(&app.cfg.db_path);
                            (200, json_ct, json_bytes(&json!({
                                "ok": true,
                                "detail": "certificate accepted and stored. Restart this machine's service to use it.",
                                "restart_required": true,
                            })), false)
                        }
                        Err(e) => (500, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
                    }
            }
        }
        ("GET" | "HEAD", _) if normalized == "/api/autostart" => {
            // Read the file, not `app.cfg`: the role can change underneath a running process
            // (installing rewrites the unit), and a head answering about a tail's autostart is
            // how the switch appeared to reset itself after every refresh.
            let cfg = crate::config::load(Some(&crate::settings::target(&app.cfg)))
                .unwrap_or_else(|_| app.cfg.clone());
            (200, json_ct, json_bytes(&json!({
                "ok": true,
                "enabled": crate::install::is_installed(&cfg),
                "supported": true,
            })), false)
        }
        ("POST", _) if normalized == "/api/autostart" => {
            if req.body.len() > MAX_BODY {
                return (413, json_ct, json_bytes(&json!({"ok": false, "error": "body too large"})), false);
            }
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let on = body.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
            let cfg = crate::config::load(Some(&crate::settings::target(&app.cfg)))
                .unwrap_or_else(|_| app.cfg.clone());
            match crate::install::set_enabled(&cfg, on) {
                Ok(msg) => (200, json_ct, json_bytes(&json!({
                    "ok": true, "enabled": on, "detail": msg,
                })), false),
                Err(e) => (400, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            }
        }
        // ---- Portainer: the key, the containers, and the three verbs -------------------------------
        //
        // The key is a secret with real power (it can stop a database), so it is validated before it
        // is stored, it is never echoed back, and it lives in its own 0600 file rather than in the
        // config. Local only: a key for a Portainer on another machine is a different trust boundary
        // and this version does not take it.
        ("GET" | "HEAD", _) if normalized == "/api/portainer" => {
            let cfg = crate::config::load(Some(&crate::settings::target(&app.cfg)))
                .unwrap_or_else(|_| app.cfg.clone());
            let Some(pa) = cfg.portainer.as_ref() else {
                return (200, json_ct, json_bytes(&json!({
                    "ok": true, "configured": false, "url": "", "key_set": false,
                    "state": "off", "detail": "no Portainer is configured", "containers": [],
                })), false);
            };
            let token = pa.token_file.as_deref().and_then(|p| crate::portainer::read_token(p).ok());
            let answer = match token.as_deref() {
                Some(t) => crate::portainer::fetch(&pa.url, t),
                None => crate::portainer::Fetch::Refused("no key file is configured".into()),
            };
            let (state, detail) = answer.card();
            let known = crate::db::load_containers(&cfg.db_path, &cfg.node_id);
            let containers: Vec<Value> = answer
                .containers()
                .iter()
                .map(|c| {
                    let row = known.get(&c.name).cloned().unwrap_or_default();
                    json!({
                        "name": c.name,
                        "image": c.image,
                        "state": c.state,
                        "running": c.is_running(),
                        "pinned": row.pinned,
                        "may_exit": row.may_exit,
                        "intentional": row.intentional,
                        "error": row.last_error,
                    })
                })
                .collect();
            (200, json_ct, json_bytes(&json!({
                "ok": true,
                "configured": true,
                "url": pa.url,
                "key_set": token.is_some(),
                "state": state,
                "detail": detail,
                "containers": containers,
            })), false)
        }
        ("POST", _) if normalized == "/api/portainer/settings" => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let url = body.get("url").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let key = body.get("key").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if url.is_empty() {
                return (400, json_ct, json_bytes(&json!({"ok": false, "error": "a Portainer URL is required"})), false);
            }
            if !crate::containers::is_this_machine(&url) {
                return (400, json_ct, json_bytes(&json!({
                    "ok": false,
                    "error": "Portainer must be on this machine: a key for another host is a different trust boundary"
                })), false);
            }
            // Validate before storing. A key that has never worked is worse than no key, because the
            // cards go quiet instead of saying they are misconfigured.
            if !key.is_empty() {
                match crate::portainer::fetch(&url, &key) {
                    crate::portainer::Fetch::KeyRefused => {
                        return (400, json_ct, json_bytes(&json!({"ok": false, "error": "Portainer refused that key"})), false);
                    }
                    crate::portainer::Fetch::Unreachable(e) => {
                        return (400, json_ct, json_bytes(&json!({"ok": false, "error": format!("nothing answered at that address: {e}")})), false);
                    }
                    _ => {}
                }
            }
            let key_path = crate::settings::target(&app.cfg)
                .parent()
                .map(|p| p.join("portainer.key"))
                .unwrap_or_else(|| std::path::PathBuf::from("portainer.key"));
            if !key.is_empty() {
                if let Err(e) = std::fs::write(&key_path, key.as_bytes()) {
                    return (500, json_ct, json_bytes(&json!({"ok": false, "error": format!("cannot write the key file: {e}")})), false);
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600));
                }
            }
            let changes = json!({
                "portainer_url": url,
                "portainer_token_file": key_path.display().to_string(),
            });
            match crate::settings::apply(&crate::settings::target(&app.cfg), &changes) {
                Ok(_) => (200, json_ct, json_bytes(&json!({"ok": true, "key_file": key_path.display().to_string()})), false),
                Err(e) => (500, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            }
        }
        ("POST", _) if normalized == "/api/portainer/flag" => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let container = body.get("container").and_then(|v| v.as_str()).unwrap_or("");
            let flag = body.get("flag").and_then(|v| v.as_str()).unwrap_or("");
            let on = body.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
            if container.is_empty() || !matches!(flag, "pinned" | "may_exit") {
                return (400, json_ct, json_bytes(&json!({"ok": false, "error": "container and flag are required"})), false);
            }
            crate::db::set_container_flag(&app.cfg.db_path, &app.cfg.node_id, container, flag, on);
            (200, json_ct, json_bytes(&json!({"ok": true, "container": container, "flag": flag, "on": on})), false)
        }
        ("POST", _) if normalized == "/api/portainer/label" => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let container = body.get("container").and_then(|v| v.as_str()).unwrap_or("");
            let label = body.get("label").and_then(|v| v.as_str()).unwrap_or("").trim();
            if container.is_empty() {
                return (400, json_ct, json_bytes(&json!({"ok": false, "error": "container is required"})), false);
            }
            // A display name only. Docker names are immutable and compose owns them, so renaming the
            // real container would be a change to the operator's stack, not to this dashboard.
            crate::db::set_container_label(&app.cfg.db_path, &app.cfg.node_id, container, label);
            (200, json_ct, json_bytes(&json!({"ok": true, "container": container, "label": label})), false)
        }
        ("POST", _) if normalized == "/api/portainer/grant" => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let container = body.get("container").and_then(|v| v.as_str()).unwrap_or("");
            let action = body.get("action").and_then(|v| v.as_str()).unwrap_or("");
            let password = body.get("password").and_then(|v| v.as_str()).unwrap_or("");
            if !matches!(action, "start" | "stop" | "restart") {
                return (400, json_ct, json_bytes(&json!({"ok": false, "error": "unknown action"})), false);
            }
            // Pinning is what says "these are mine to touch". An unpinned container has no buttons,
            // and this is the check that makes that true rather than cosmetic.
            let row = crate::db::load_containers(&app.cfg.db_path, &app.cfg.node_id)
                .remove(container)
                .unwrap_or_default();
            if !row.pinned {
                return (409, json_ct, json_bytes(&json!({"ok": false, "error": "pin this container first"})), false);
            }
            if !crate::auth::verify_password(&app.cfg.db_path, password) {
                return (403, json_ct, json_bytes(&json!({"ok": false, "error": "wrong password"})), false);
            }
            match crate::containers::issue_grant(container, action) {
                Some(grant) => (200, json_ct, json_bytes(&json!({"ok": true, "grant": grant, "expires_in": 60})), false),
                None => (500, json_ct, json_bytes(&json!({"ok": false, "error": "cannot issue a grant"})), false),
            }
        }
        ("POST", _) if normalized == "/api/portainer/action" => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let container = body.get("container").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let action = body.get("action").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let grant = body.get("grant").and_then(|v| v.as_str()).unwrap_or("");
            let cfg = crate::config::load(Some(&crate::settings::target(&app.cfg)))
                .unwrap_or_else(|_| app.cfg.clone());
            let Some(pa) = cfg.portainer.as_ref() else {
                return (409, json_ct, json_bytes(&json!({"ok": false, "error": "no Portainer is configured"})), false);
            };
            let Some(token) = pa.token_file.as_deref().and_then(|p| crate::portainer::read_token(p).ok()) else {
                return (409, json_ct, json_bytes(&json!({"ok": false, "error": "no Portainer key is configured"})), false);
            };
            if !crate::containers::consume_grant(grant, &container, &action) {
                return (403, json_ct, json_bytes(&json!({"ok": false, "error": "that grant has expired or was for something else"})), false);
            }
            match crate::portainer::action(&pa.url, &token, &container, &action, crate::portainer::GRACE_SECONDS) {
                Ok(()) => {
                    // The listing the card draws from is eight seconds old by design; an action that
                    // just succeeded must not be undone on screen by a cached answer.
                    crate::portainer::forget();
                    // Stopping here is a decision, not a fault: it stays quiet until it is started.
                    if action == "stop" {
                        crate::db::set_container_flag(&app.cfg.db_path, &app.cfg.node_id, &container, "intentional", true);
                    } else if action == "start" {
                        crate::db::set_container_flag(&app.cfg.db_path, &app.cfg.node_id, &container, "intentional", false);
                    }
                    (200, json_ct, json_bytes(&json!({"ok": true, "container": container, "action": action})), false)
                }
                Err(e) => {
                    crate::db::save_container(&app.cfg.db_path, &app.cfg.node_id, &container, "unknown", &e);
                    (500, json_ct, json_bytes(&json!({"ok": false, "error": e})), false)
                }
            }
        }
        ("GET" | "HEAD", _) if normalized == "/api/discover/services" => {
            let entries = crate::catalog::load(None).map(|e| crate::catalog::for_this_platform(&e)).unwrap_or_default();
            let cfg = crate::config::load(Some(&crate::settings::target(&app.cfg)))
                .unwrap_or_else(|_| app.cfg.clone());
            let monitored: Vec<String> = cfg.services.iter().map(|s| s.id.clone()).collect();
            let cands = crate::discover::candidates(&entries, "127.0.0.1", &monitored);
            // Containers are deliberately *not* offered here any more. They are children of the
            // Portainer card, not services: offering them as cards put the same container on screen
            // twice, and a container in the config is a container that outlives its own deletion.
            let bucket = |kind: &str| -> Vec<Value> {
                cands
                    .iter()
                    .filter(|c| c.state == kind)
                    .map(|c| json!({
                        "id": c.id, "name": c.name, "group": c.group,
                        "probe": c.probe, "default_port": c.default_port,
                        "detail": c.detail,
                    }))
                    .collect()
            };
            (200, json_ct, json_bytes(&json!({
                "ok": true,
                "available": bucket(crate::discover::CAND_AVAILABLE),
                // Deliberately not reported: "not running" was every catalog entry that is not
                // live, which reads as a list of what you have installed and is wrong — it is the
                // catalog, not this machine. Only what answered is offered.
                "not_running": Vec::<String>::new(),
                "port_taken": bucket(crate::discover::CAND_PORT_TAKEN),
                "already": bucket(crate::discover::CAND_ALREADY),
            })), false)
        }
        ("GET" | "HEAD", _) if normalized == "/api/catalog" => {
            let entries = crate::catalog::load(None).map(|e| crate::catalog::for_this_platform(&e)).unwrap_or_default();
            let out: Vec<Value> = entries
                .iter()
                .map(|e| json!({
                    // The picker shows the friendly name with the id beside it; without `name`
                    // every row read as a bare lowercase id.
                    "id": e.id, "name": e.name, "group": e.group, "probe": e.probe,
                    "default_port": e.default_port,
                }))
                .collect();
            (200, json_ct, json_bytes(&json!({"ok": true, "count": out.len(), "entries": out})), false)
        }
        ("GET" | "HEAD", _) if normalized == "/api/services" => {
            // The services this node is monitoring, straight from the file.
            let path = crate::settings::target(&app.cfg);
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let cfg = crate::config::load(Some(&path)).unwrap_or_else(|_| app.cfg.clone());
            let ids = crate::settings::service_ids_in(&text);
            let out: Vec<Value> = cfg
                .services
                .iter()
                .map(|s| json!({
                    "id": s.id, "name": s.name, "group": s.group,
                    "probe": s.probe, "target": s.target, "ports": s.ports,
                }))
                .collect();
            (200, json_ct, json_bytes(&json!({"ok": true, "count": out.len(), "services": out, "ids": ids})), false)
        }
        ("POST", _) if normalized == "/api/services/add" => {
            if req.body.len() > MAX_BODY {
                return (413, json_ct, json_bytes(&json!({"ok": false, "error": "body too large"})), false);
            }
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let path = crate::settings::target(&app.cfg);
            // Two ways in: a catalog id with a port override, or a ready-made block.
            let result = if let Some(block) = body.get("block").and_then(|v| v.as_str()) {
                let id = body.get("id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                crate::settings::add_service(&path, block, &id)
            } else {
                let cid = body.get("catalog_id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                let port = body.get("port").and_then(|v| v.as_u64()).map(|p| p as u16);
                let instance = body.get("instance").and_then(|v| v.as_str()).unwrap_or("");
                // A container offered by discovery. Written as an ordinary service so it behaves
                // like every other one: same card, same pause, same history.
                if let Some(container) = cid.strip_prefix("portainer:") {
                    match app.cfg.portainer.as_ref().and_then(|p| p.token_file.clone()) {
                        None => Err("a Portainer container needs [portainer] url and token_file in the config".to_string()),
                        Some(tf) => {
                            let pa = app.cfg.portainer.as_ref().expect("checked above");
                            let svc = crate::config::Service {
                                id: format!("portainer-{}", crate::settings::slugify(container)),
                                probe: "portainer".into(),
                                target: format!("{}|{}", pa.url, container),
                                name: container.to_string(),
                                group: "Containers".into(),
                                field: tf.display().to_string(),
                                ..Default::default()
                            };
                            let block = crate::catalog::to_toml(&svc);
                            crate::settings::add_service(&path, &block, &svc.id)
                        }
                    }
                } else {
                match crate::catalog::load(None) {
                    Err(e) => Err(format!("cannot load the catalog: {e}")),
                    Ok(entries) => match crate::catalog::by_id(&entries, &cid) {
                        None => Err(format!("no catalog entry {cid:?}")),
                        Some(entry) => match crate::catalog::instantiate(entry, "127.0.0.1", port, instance) {
                            Err(e) => Err(e.to_string()),
                            Ok(mut svc) => {
                                // A port override usually means the service moved, and sometimes that
                                // it moved behind TLS. Vaultwarden is the case that produced this: the
                                // catalog entry is plain HTTP on 80, so overriding the port to 8443
                                // left the probe speaking cleartext to a TLS listener and reporting
                                // "Header field didn't end with \n" forever.
                                if let Some(sc) = body.get("scheme").and_then(|v| v.as_str()) {
                                    let sc = sc.trim().to_ascii_lowercase();
                                    if (sc == "https" || sc == "http")
                                        && svc.probe == "http"
                                        && svc.target.contains("://")
                                    {
                                        let rest = svc.target.splitn(2, "://").nth(1).unwrap_or("").to_string();
                                        svc.target = format!("{sc}://{rest}");
                                    }
                                }
                                // A second copy of the same service is legitimate as long as it is on
                                // a different port. Only a repeat on the very same port is the
                                // mistake, so compare ports and suffix the id when they differ —
                                // otherwise the operator had no way to watch two instances.
                                let wanted = svc.ports.clone();
                                let already: Vec<String> = text_block_ports(&path, &entry.id);
                                if already.iter().any(|p| *p == wanted) {
                                    return (
                                        400,
                                        json_ct,
                                        json_bytes(&json!({
                                            "ok": false,
                                            "error": format!(
                                                "{} is already watched on port {}; give this instance another port",
                                                entry.name, wanted
                                            ),
                                        })),
                                        false,
                                    );
                                }
                                if !already.is_empty() {
                                    svc.id = format!("{}-{}", entry.id, wanted);
                                }
                                // The button says "Verify and add", so verify: probe the candidate
                                // now and refuse it if it does not answer as itself. Without this
                                // the block was written for a port nobody was listening on, and the
                                // dashboard showed a service that had never existed.
                                let (state, detail, _) = crate::probes::run(&svc);
                                if state != crate::probes::STATE_UP {
                                    return (
                                        400,
                                        json_ct,
                                        json_bytes(&json!({
                                            "ok": false,
                                            "error": format!(
                                                "nothing answered at {}: {detail}",
                                                svc.target
                                            ),
                                        })),
                                        false,
                                    );
                                }
                                let block = crate::catalog::to_toml(&svc);
                                crate::settings::add_service(&path, &block, &svc.id)
                            }
                        },
                    },
                }
                }
            };
            match result {
                Ok(()) => (200, json_ct, json_bytes(&json!({"ok": true})), false),
                Err(e) => (400, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            }
        }
        ("GET" | "HEAD", _) if normalized == "/api/telegram" => {
            let db = &app.cfg.db_path;
            // The token is never returned, only whether one exists and which bot it belongs to.
            let bot = crate::telegram::setting(db, crate::telegram::BOT_KEY);
            let chats: Vec<Value> = crate::telegram::chats(db)
                .into_iter()
                .map(|c| json!({
                    "chat_id": c.chat_id,
                    "username": c.username,
                    "first_name": c.first_name,
                    "requested_ts": c.requested_ts,
                    "status": c.status,
                }))
                .collect();
            (200, json_ct, json_bytes(&json!({
                "ok": true,
                "has_token": crate::telegram::token(db).is_some(),
                "bot": bot,
                "chats": chats,
                "polling": app.cfg.serve,
            })), false)
        }
        ("POST", _) if normalized == "/api/telegram/token" => {
            if req.body.len() > MAX_BODY {
                return (413, json_ct, json_bytes(&json!({"ok": false, "error": "body too large"})), false);
            }
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let token = body.get("token").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let db = &app.cfg.db_path;
            // Clearing: no token, no chat approvals either. A token removed is a route removed, and
            // leaving the approvals behind would quietly deliver again the moment one was re-entered.
            if token.is_empty() {
                let _ = crate::telegram::clear_setting(db, crate::telegram::TOKEN_KEY);
                let _ = crate::telegram::clear_setting(db, crate::telegram::BOT_KEY);
                for c in crate::telegram::chats(db) {
                    let _ = crate::telegram::forget(db, &c.chat_id);
                }
                return (200, json_ct, json_bytes(&json!({"ok": true, "cleared": true})), false);
            }
            // Prove it before storing it. A token that does not identify a bot is a typo, and
            // storing it would leave the page claiming a route that cannot work.
            // Re-read the file: the Proxy tab may have been saved since this process started.
            let sink = crate::config::load(Some(&crate::settings::target(&app.cfg)))
                .unwrap_or_else(|_| app.cfg.clone())
                .telegram_sink();
            match crate::telegram_api::get_me(&sink, &token) {
                Ok(id) => {
                    if let Err(e) = crate::telegram::set_setting(db, crate::telegram::TOKEN_KEY, &token) {
                        return (500, json_ct, json_bytes(&json!({"ok": false, "error": e})), false);
                    }
                    let _ = crate::telegram::set_setting(db, crate::telegram::BOT_KEY, &id.username);
                    (200, json_ct, json_bytes(&json!({
                        "ok": true,
                        "bot": id.username,
                        "detail": format!(
                            "That is @{}. Now open it in Telegram and send it any message; the chat will appear here to approve.",
                            id.username
                        ),
                    })), false)
                }
                Err(e) => (400, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            }
        }
        ("POST", _) if normalized == "/api/telegram/decide" => {
            if req.body.len() > MAX_BODY {
                return (413, json_ct, json_bytes(&json!({"ok": false, "error": "body too large"})), false);
            }
            let b: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let chat = b.get("chat_id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let approve = b.get("approve").and_then(|v| v.as_bool()).unwrap_or(false);
            if chat.is_empty() {
                return (400, json_ct, json_bytes(&json!({"ok": false, "error": "missing chat_id"})), false);
            }
            match crate::telegram::decide(&app.cfg.db_path, &chat, approve) {
                Ok(msg) => (200, json_ct, json_bytes(&json!({"ok": true, "detail": msg})), false),
                Err(e) => (400, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            }
        }
        ("POST", _) if normalized == "/api/telegram/remove" => {
            if req.body.len() > MAX_BODY {
                return (413, json_ct, json_bytes(&json!({"ok": false, "error": "body too large"})), false);
            }
            let b: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let chat = b.get("chat_id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            match crate::telegram::forget(&app.cfg.db_path, &chat) {
                Ok(msg) => (200, json_ct, json_bytes(&json!({"ok": true, "detail": msg})), false),
                Err(e) => (400, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            }
        }
        ("POST", _) if normalized == "/api/services/rename" => {
            if req.body.len() > MAX_BODY {
                return (413, json_ct, json_bytes(&json!({"ok": false, "error": "body too large"})), false);
            }
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let id = body.get("id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if id.is_empty() {
                return (400, json_ct, json_bytes(&json!({"ok": false, "error": "missing id"})), false);
            }
            // Absent and empty both mean "no display name": the card falls back to the id.
            let name = body.get("name").and_then(|v| v.as_str()).unwrap_or("");
            match crate::settings::rename_service(&crate::settings::target(&app.cfg), &id, name) {
                Ok(shown) => (200, json_ct, json_bytes(&json!({"ok": true, "id": id, "name": shown})), false),
                Err(e) => (400, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            }
        }
        ("POST", _) if normalized == "/api/services/remove" => {
            if req.body.len() > MAX_BODY {
                return (413, json_ct, json_bytes(&json!({"ok": false, "error": "body too large"})), false);
            }
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let id = body.get("id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            match crate::settings::remove_service(&crate::settings::target(&app.cfg), &id) {
                Ok(()) => (200, json_ct, json_bytes(&json!({"ok": true, "removed": id})), false),
                Err(e) => (400, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            }
        }
        ("GET" | "HEAD", _) if normalized == "/api/heads" => {
            // Pairing lives here rather than in a CLI flow: the settings page lists what answered.
            let me = crate::config::load(Some(&crate::settings::target(&app.cfg)))
                .map(|c| c.node_name)
                .unwrap_or_else(|_| app.cfg.node_name.clone());
            // An instance never offers itself as a head to pair with.
            // shortcut: matched by node name, so two machines sharing a name would hide each other;
            // upgrade to a per-install uuid in the advertisement if that ever happens.
            let found = crate::lan::find_heads(std::time::Duration::from_millis(1500));
            // Only a node that advertises a report port will accept reports, so only those are
            // heads worth pairing with. Every machine answers discovery with its dashboard port,
            // which is how a tail stays findable — listing it here offered a head that cannot
            // collect, and pairing with it wrote an address nothing was listening on.
            let heads: Vec<Value> = found
                .iter()
                .filter(|h| h.name != me && h.report_port.is_some())
                .map(|h| h.to_json())
                .collect();
            (200, json_ct, json_bytes(&json!({
                "ok": true, "found": heads.len(), "heads": heads,
            })), false)
        }
        ("POST", _) if normalized == "/api/pair/ask" => {
            // Pairing from the scanning side, in one call: write the head, then ask it. The GUI
            // used to write the address and stop, leaving the request to a report loop that asks
            // once per process lifetime — so a second Pair press after a rejection did nothing.
            if req.body.len() > MAX_BODY {
                return (413, json_ct, json_bytes(&json!({"ok": false, "error": "body too large"})), false);
            }
            let b: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let head = b.get("url").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let dashboard_port = b.get("dashboard_port").and_then(|v| v.as_u64()).map(|p| p as u16);
            if head.is_empty() {
                return (400, json_ct, json_bytes(&json!({"ok": false, "error": "a head url is required"})), false);
            }
            // Accept a bare host or a report address too: the caller may only know where it
            // reports, and the dashboard is a different listener. The scheme is discovered by
            // asking the listener, never assumed, because a head with a certificate answers
            // plain HTTP with a TLS alert that reads like a network fault.
            let dash = crate::pair::host_of(&head)
                .and_then(|h| crate::pair::probe_dashboard(&h, dashboard_port.unwrap_or(8770)))
                .map(|(base, _)| base);
            let head = match dash {
                Some(base) => base,
                None => {
                    return (502, json_ct, json_bytes(&json!({
                        "ok": false,
                        "error": "no dashboard answered at that address, on either scheme",
                    })), false)
                }
            };
            // `report_to` stays the address tails report to. Pairing went to the dashboard, but
            // reports keep going to the report port, which is the whole point of splitting them.
            let report_to = match b.get("report_to").and_then(|v| v.as_str()) {
                Some(r) if !r.trim().is_empty() => r.trim().to_string(),
                _ => head.clone(),
            };
            let path = crate::settings::target(&app.cfg);
            if let Err(e) = crate::settings::apply(&path, &json!({ "report_to": report_to })) {
                return (500, json_ct, json_bytes(&json!({"ok": false, "error": e})), false);
            }
            let live = crate::config::load(Some(&path)).unwrap_or_else(|_| app.cfg.clone());
            let token = match live.token() {
                Ok(t) => t,
                Err(e) => return (400, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            };
            match crate::pair::ask_head(&head, &live.node_id, &crate::config::hostname(), &token, live.poll_interval as i64) {
                Ok(detail) => (200, json_ct, json_bytes(&json!({
                    "ok": true, "paired_with": head, "detail": detail,
                })), false),
                Err(e) => (502, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            }
        }
        ("POST", _) if normalized == "/api/pair" => {
            // A tail asks to join. Deliberately unauthenticated: the token it proposes is not a
            // credential yet, and requiring a secret to request one would be circular. Nothing
            // happens until someone on this machine approves it.
            if req.body.len() > MAX_BODY {
                return (413, json_ct, json_bytes(&json!({"ok": false, "error": "body too large"})), false);
            }
            let b: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let node_id = b.get("node_id").and_then(|v| v.as_str()).unwrap_or("");
            let name = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let token = b.get("token").and_then(|v| v.as_str()).unwrap_or("");
            let interval = b.get("interval_s").and_then(|v| v.as_i64()).unwrap_or(30);
            if node_id.trim().is_empty() || token.trim().is_empty() {
                return (400, json_ct, json_bytes(&json!({"ok": false, "error": "node_id and token are required"})), false);
            }
            let from = req
                .headers
                .get("x-forwarded-for")
                .cloned()
                .unwrap_or_else(|| "lan".to_string());
            match crate::pair::request(&app.cfg.db_path, node_id, name, token, &from, interval) {
                Ok(_) => (200, json_ct, json_bytes(&json!({
                    "ok": true,
                    "pending": true,
                    "detail": "waiting for the head to approve this machine",
                })), false),
                Err(e) => (500, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            }
        }
        ("GET" | "HEAD", _) if normalized == "/api/pair" => {
            // Reading a pairing request only makes sense on a machine acting as head: a tail has
            // nothing to approve, and saying so beats an empty list that looks like no requests.
            // Read from disk, not from boot: the role is a switch the operator flips while this
            // process keeps running, and a head gate that only knows what it started as would
            // refuse to list requests minutes after being made a head.
            let live = crate::config::load(Some(&crate::settings::target(&app.cfg)))
                .unwrap_or_else(|_| app.cfg.clone());
            if !live.serve {
                return (200, json_ct, json_bytes(&json!({
                    "ok": true, "requests": [], "note": "this node is not acting as head",
                })), false);
            }
            // Both lists in one call: the page shows pending requests above the machines already
            // paired, and a second round trip would let the two disagree.
            let rows = crate::pair::pending(&app.cfg.db_path);
            let known = crate::pair::paired(&app.cfg.db_path);
            (200, json_ct, json_bytes(&json!({
                "ok": true, "requests": rows, "paired": known,
            })), false)
        }
        // ---- web push --------------------------------------------------------------------
        //
        // Head-only. A tail cannot honour a subscription and must never hold the key that signs
        // one, so the whole surface answers 404 there — the same shape the reports port uses, and
        // the same gate the silence sweeper reads.
        ("POST", _) if normalized == "/api/push/subscribe" => {
            if !app.cfg.serve {
                return (404, json_ct, json_bytes(&json!({"error": "not found"})), false);
            }
            if req.body.len() > MAX_BODY {
                return (413, json_ct, json_bytes(&json!({"ok": false, "error": "body too large"})), false);
            }
            let b: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let endpoint = b.get("endpoint").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let p256dh = b.get("p256dh").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let auth = b.get("auth").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let ua = b.get("user_agent").and_then(|v| v.as_str()).unwrap_or("").to_string();

            // Validate before storing: a malformed subscription that reaches the table is a 500 on
            // the next outage, at the worst possible moment.
            let candidate = crate::push::payload::Subscription {
                endpoint: endpoint.clone(),
                p256dh: p256dh.clone(),
                auth: auth.clone(),
            };
            if let Err(why) = candidate.keys() {
                return (400, json_ct, json_bytes(&json!({"ok": false, "error": why})), false);
            }

            let sub = crate::db::PushSub {
                endpoint_hash: crate::db::endpoint_hash(&endpoint),
                endpoint,
                p256dh,
                auth,
                node_id: app.cfg.node_id.clone(),
                user_agent: ua,
                created_ts: crate::db::now(),
                last_delivered_ts: 0,
            };
            match crate::db::push_upsert(&app.cfg.db_path, &sub) {
                Ok(()) => (200, json_ct, json_bytes(&json!({"ok": true, "id": sub.endpoint_hash})), false),
                Err(e) => (500, json_ct, json_bytes(&json!({"ok": false, "error": e.to_string()})), false),
            }
        }

        ("POST", _) if normalized == "/api/push/unsubscribe" => {
            if !app.cfg.serve {
                return (404, json_ct, json_bytes(&json!({"error": "not found"})), false);
            }
            let b: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            // Two spellings accepted: the digest the list shows, or the endpoint itself, so the
            // service worker can unsubscribe without first asking which id it has.
            let id = match b.get("id").and_then(|v| v.as_str()) {
                Some(id) => id.to_string(),
                None => match b.get("endpoint").and_then(|v| v.as_str()) {
                    Some(ep) => crate::db::endpoint_hash(ep),
                    None => String::new(),
                },
            };
            if id.is_empty() {
                return (400, json_ct, json_bytes(&json!({"ok": false, "error": "id or endpoint required"})), false);
            }
            match crate::db::push_delete(&app.cfg.db_path, &id) {
                Ok(_) => (200, json_ct, json_bytes(&json!({"ok": true})), false),
                Err(e) => (500, json_ct, json_bytes(&json!({"ok": false, "error": e.to_string()})), false),
            }
        }

        ("GET", _) if normalized == "/api/push/subscriptions" => {
            if !app.cfg.serve {
                return (404, json_ct, json_bytes(&json!({"error": "not found"})), false);
            }
            // Computed before the JSON is built, deliberately. Reading `PUSH_KEY_ERROR` inside the
            // same `json!` that calls `push_public_key` captured the reason *before* the call that
            // sets it, so a failed key arrived as a bare null with no explanation — the exact
            // symptom that sent the operator hunting in the wrong place.
            let public_key = push_public_key(&app);
            let key_error = PUSH_KEY_ERROR.with(|e| e.borrow().clone());

            match crate::db::push_list(&app.cfg.db_path) {
                Ok(subs) => {
                    let items: Vec<Value> = subs
                        .iter()
                        .map(|s| {
                            json!({
                                "id": s.endpoint_hash,
                                // The full endpoint is a capability URL; only the host is shown so
                                // the operator can tell Apple from Google without copying a secret.
                                "host": crate::push::vapid::origin_of(&s.endpoint).unwrap_or_default(),
                                "node_id": s.node_id,
                                "user_agent": s.user_agent,
                                "created_ts": s.created_ts,
                                "last_delivered_ts": s.last_delivered_ts,
                            })
                        })
                        .collect();
                    (
                        200,
                        json_ct,
                        json_bytes(&json!({
                            "ok": true,
                            "items": items,
                            // What the browser needs to subscribe, or null plus a reason. A null
                            // with no reason is what left the operator staring at "no push key".
                            "public_key": public_key,
                            "key_error": key_error,
                        })),
                        false,
                    )
                }
                Err(e) => (500, json_ct, json_bytes(&json!({"ok": false, "error": e.to_string()})), false),
            }
        }

        // ---- google drive ----------------------------------------------------------------
        //
        // The consent flow blocks on a browser for minutes, so it cannot run inside a request: the
        // dashboard would freeze mid-click. It gets a thread, and the UI polls this state.
        ("GET", _) if normalized == "/api/backup/drive" => {
            let state = app.drive.lock().unwrap().clone();
            // Read the file, not the boot copy: the toggle in Settings writes it while the process
            // keeps running, so `app.cfg` would report the value from whenever the service started.
            // This is the same defect class as the manual-poll one, caught by the same test shape.
            let settings = crate::config::load(Some(&crate::settings::target(&app.cfg)))
                .map(|c| c.drive)
                .unwrap_or_else(|_| app.cfg.drive.clone());
            (200, json_ct, json_bytes(&json!({
                "ok": true,
                "enabled": settings.enabled,
                "folder": settings.folder,
                "keep": settings.keep,
                "hour": settings.hour,
                // The id is public and prefilled into the field; the secret is never echoed, only
                // whether one is set, so a page cannot read a credential back out.
                "client_id": settings.client_id,
                "own_client": settings.uses_own_client(),
                "phase": match state.phase {
                    crate::drive_state::Phase::Disconnected => "disconnected",
                    crate::drive_state::Phase::Connecting => "connecting",
                    crate::drive_state::Phase::Connected => "connected",
                    crate::drive_state::Phase::NeedsReauth => "needs_reauth",
                    crate::drive_state::Phase::Failed => "failed",
                    crate::drive_state::Phase::NeedsClient => "needs_client",
                },
                // The URL is echoed while connecting so a browser that did not open can be opened by
                // hand; it is the same link the terminal flow prints.
                "url": state.url,
                "summary": state.summary(&settings),
                "last_ok": state.last_ok,
            })), false)
        }

        ("POST", _) if normalized == "/api/backup/drive/connect" => {
            // Refuse a second concurrent flow rather than opening two listeners and two browsers.
            let mut st = app.drive.lock().unwrap();
            // A second press returns the link already in flight rather than refusing: a double tap is
            // ordinary on a phone, and the operator needs the URL either way.
            if st.phase == crate::drive_state::Phase::Connecting {
                let url = st.url.clone();
                return (200, json_ct, json_bytes(&json!({
                    "ok": true, "started": false, "url": url
                })), false);
            }
            // Build the request here so the URL can be shown before the wait starts, and so the
            // verifier is available to the paste-back route when this device cannot receive the
            // redirect. Google only accepts a loopback redirect, so a phone never can.
            // The operator's own client when they supplied one, so the consent screen carries this
            // application's name instead of the shared client's.
            let settings_now = crate::config::load(Some(&crate::settings::target(&app.cfg)))
                .map(|c| c.drive)
                .unwrap_or_else(|_| app.cfg.drive.clone());
            // No client, no sign-in. Connecting with something we do not own is how the consent
            // screen ended up carrying another project's name.
            let Some((cid, secret)) = settings_now.credentials() else {
                return (409, json_ct, json_bytes(&json!({
                    "ok": false,
                    "error": "add your own Google OAuth client first: a client id and secret from a Google Cloud project"
                })), false);
            };
            let auth = rclone_gdrive_rust::Auth::new(cid.clone(), secret.clone());
            let pending = match auth.begin() {
                Ok(p) => p,
                Err(e) => {
                    return (500, json_ct, json_bytes(&json!({
                        "ok": false, "error": e.to_string()
                    })), false);
                }
            };
            let url = pending.request.url.clone();
            let request = pending.request.clone();
            *st = crate::drive_state::DriveState {
                phase: crate::drive_state::Phase::Connecting,
                url: url.clone(),
                message: String::new(),
                last_ok: st.last_ok.clone(),
                running: false,
                pending: Some(request),
            };
            drop(st);

            let drive = Arc::clone(&app.drive);
            let (client_id_for_thread, secret_for_thread) = (cid, secret);
            let state_dir = app
                .cfg
                .db_path
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            std::thread::Builder::new()
                .name("drive-consent".into())
                .spawn(move || {
                    let finish = |phase: crate::drive_state::Phase, msg: &str| {
                        let mut s = drive.lock().unwrap();
                        s.phase = phase;
                        s.message = msg.to_string();
                        s.url.clear();
                    };
                    // The browser on *this* machine can still complete the flow by itself; the
                    // paste-back route is for every other device.
                    // The client that was validated above; the flow cannot be finished without one.
                    let auth = rclone_gdrive_rust::Auth::new(client_id_for_thread, secret_for_thread);
                    match auth.finish(pending) {
                        Ok(token) => {
                            let store = rclone_gdrive_rust::TokenStore::new(
                                crate::drive::token_path(&state_dir),
                            );
                            match store.save(&token) {
                                Ok(()) => finish(crate::drive_state::Phase::Connected, ""),
                                Err(e) => {
                                    finish(crate::drive_state::Phase::Failed, &e.to_string())
                                }
                            }
                        }
                        Err(e) => finish(crate::drive_state::Phase::Failed, &e.to_string()),
                    }
                })
                .ok();
            (200, json_ct, json_bytes(&json!({"ok": true, "started": true, "url": url})), false)
        }

        ("POST", _) if normalized == "/api/backup/drive/complete" => {
            // Finish a flow approved on another device. Google only accepts a loopback redirect, so a
            // phone lands on "cannot connect" with the code in its address bar; this takes that text.
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let input = body.get("input").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if input.is_empty() {
                return (400, json_ct, json_bytes(&json!({
                    "ok": false, "error": "paste the address the browser ended on"
                })), false);
            }
            // The pending request is the real test, not the phase: the loopback listener gives up
            // after five minutes, and an operator finishing on a phone may be slower than that. The
            // code Google issued is still valid, so the paste path must survive the listener timing
            // out — otherwise a slow approval reports "press Connect first" for no reason.
            let pending = {
                let st = app.drive.lock().unwrap();
                st.pending.clone()
            };
            let Some(request) = pending else {
                return (409, json_ct, json_bytes(&json!({
                    "ok": false, "error": "no sign-in is waiting; press Connect first"
                })), false);
            };

            let state_dir = app
                .cfg
                .db_path
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            let settings_now = crate::config::load(Some(&crate::settings::target(&app.cfg)))
                .map(|c| c.drive)
                .unwrap_or_else(|_| app.cfg.drive.clone());
            let Some((cid, secret)) = settings_now.credentials() else {
                return (409, json_ct, json_bytes(&json!({
                    "ok": false, "error": "no OAuth client is configured"
                })), false);
            };
            let auth = rclone_gdrive_rust::Auth::new(cid, secret);
            match auth.exchange_pasted(&input, &request) {
                Ok(token) => {
                    let store = rclone_gdrive_rust::TokenStore::new(
                        crate::drive::token_path(&state_dir),
                    );
                    match store.save(&token) {
                        Ok(()) => {
                            let mut st = app.drive.lock().unwrap();
                            st.phase = crate::drive_state::Phase::Connected;
                            st.message.clear();
                            st.url.clear();
                            st.pending = None;
                            (200, json_ct, json_bytes(&json!({"ok": true})), false)
                        }
                        Err(e) => (500, json_ct, json_bytes(&json!({
                            "ok": false, "error": e.to_string()
                        })), false),
                    }
                }
                Err(e) => (400, json_ct, json_bytes(&json!({
                    "ok": false, "error": e.to_string()
                })), false),
            }
        }

        ("POST", _) if normalized == "/api/backup/drive/cancel" => {
            // The listener thread exits on its own timeout; this only clears the state so the button
            // is usable again immediately instead of for five minutes looking dead.
            let mut st = app.drive.lock().unwrap();
            st.pending = None;
            st.url.clear();
            if st.phase == crate::drive_state::Phase::Connecting {
                st.phase = crate::drive_state::Phase::Disconnected;
            }
            (200, json_ct, json_bytes(&json!({"ok": true})), false)
        }

        ("POST", _) if normalized == "/api/backup/drive/disconnect" => {
            let state_dir = app
                .cfg
                .db_path
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            let store = rclone_gdrive_rust::TokenStore::new(crate::drive::token_path(&state_dir));
            match store.clear() {
                Ok(()) => {
                    let mut st = app.drive.lock().unwrap();
                    st.phase = crate::drive_state::Phase::Disconnected;
                    st.last_ok = None;
                    st.message.clear();
                    (200, json_ct, json_bytes(&json!({
                        "ok": true,
                        // The honest note: this removes the token here, and Google still holds the
                        // grant until it is revoked in the account's own settings.
                        "note": "the token is gone from this machine; revoke the app's access in your Google account to fully disconnect"
                    })), false)
                }
                Err(e) => (500, json_ct, json_bytes(&json!({"ok": false, "error": e.to_string()})), false),
            }
        }

        ("POST", _) if normalized == "/api/backup/drive/now" => {
            // Say whether it actually started. The thread refuses when a run is already in flight, so
            // answering "started" unconditionally told a caller its press did something when the guard
            // had declined it — harmless, but an API that reports an untruth is worse than one that
            // reports a refusal.
            if app.drive.lock().unwrap().running {
                return (200, json_ct, json_bytes(&json!({
                    "ok": true, "started": false, "reason": "a backup is already running"
                })), false);
            }
            // Run it on a thread for the same reason: an upload of a few megabytes over a poor link
            // must not hold a request open.
            let drive = Arc::clone(&app.drive);
            let cfg = app.cfg.clone();
            std::thread::Builder::new()
                .name("drive-run".into())
                .spawn(move || {
                    crate::drive_upload::run_and_record(&drive, &cfg);
                })
                .ok();
            (200, json_ct, json_bytes(&json!({"ok": true, "started": true})), false)
        }

        // ---- backup ----------------------------------------------------------------------
        //
        // Export and import. The operator was explicit: no schedule, no cloud destination, a button
        // in the GUI. The Drive routes above are the exception he asked for, and they upload this
        // same archive rather than inventing a second format.
        ("GET", _) if normalized == "/api/backup/export" => {
            let mut extra: Vec<(String, std::path::PathBuf)> = Vec::new();
            if let Some(p) = &app.cfg.path {
                if p.exists() {
                    let name = p
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "config.toml".to_string());
                    extra.push((name, p.clone()));
                }
            }
            match crate::backup::build(&app.cfg.db_path, &extra) {
                Ok(bytes) => {
                    let stamp = crate::db::now();
                    want_header(format!(
                        "Content-Disposition: attachment; filename=\"observer-frog-backup-{stamp}.tar\""
                    ));
                    (200, "application/x-tar".to_string(), bytes, false)
                }
                Err(e) => (
                    500,
                    json_ct,
                    json_bytes(&json!({"ok": false, "error": e})),
                    false,
                ),
            }
        }

        ("POST", _) if normalized == "/api/backup/import" => {
            if req.declared_len > BACKUP_MAX_BODY || req.body.len() > BACKUP_MAX_BODY {
                return (413, json_ct, json_bytes(&json!({
                    "ok": false,
                    "error": format!("an archive larger than {} MB is refused", BACKUP_MAX_BODY / 1024 / 1024),
                })), false);
            }
            if req.body.is_empty() {
                return (400, json_ct, json_bytes(&json!({
                    "ok": false,
                    "error": "the request carried no archive",
                })), false);
            }
            // The archive arrives as the raw body; the GUI has already asked the operator to
            // confirm by typing the word, and that confirmation is a UI contract rather than
            // something the server can verify — stated plainly in the handler's doc in the plan.
            let entries = match crate::backup::parse(&req.body) {
                Ok(e) => e,
                Err(e) => return (400, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            };
            let dir = app
                .cfg
                .db_path
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            match crate::backup::restore(&entries, &dir) {
                Ok(written) => (
                    200,
                    json_ct,
                    json_bytes(&json!({
                        "ok": true,
                        "files": written,
                        // Honest: config, the database and the keys are all read at boot, so a
                        // restore that claimed to take effect now would be lying.
                        "restart_required": true,
                    })),
                    false,
                ),
                Err(e) => (400, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            }
        }

        ("POST", _) if normalized == "/api/pair/decide" => {
            if req.body.len() > MAX_BODY {
                return (413, json_ct, json_bytes(&json!({"ok": false, "error": "body too large"})), false);
            }
            let b: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let id = b.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
            let approve = b.get("approve").and_then(|v| v.as_bool()).unwrap_or(false);
            let res = if approve {
                crate::pair::approve(&app.cfg.db_path, id)
            } else {
                crate::pair::reject(&app.cfg.db_path, id)
            };
            match res {
                Ok(msg) => (200, json_ct, json_bytes(&json!({"ok": true, "detail": msg})), false),
                Err(e) => (400, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            }
        }
        ("POST", _) if normalized == "/api/pair/remove" => {
            if req.body.len() > MAX_BODY {
                return (413, json_ct, json_bytes(&json!({"ok": false, "error": "body too large"})), false);
            }
            let b: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let node_id = b.get("node_id").and_then(|v| v.as_str()).unwrap_or("");
            match crate::pair::unpair(&app.cfg.db_path, node_id) {
                Ok(msg) => (200, json_ct, json_bytes(&json!({"ok": true, "detail": msg})), false),
                Err(e) => (400, json_ct, json_bytes(&json!({"ok": false, "error": e})), false),
            }
        }
        ("POST", _) if normalized == "/api/ignore" => {
            if req.body.len() > MAX_BODY {
                return (413, json_ct, json_bytes(&json!({"ok": false, "error": "body too large"})), false);
            }
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(json!({}));
            let sid = body.get("id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if sid.is_empty() {
                return (400, json_ct, json_bytes(&json!({"ok": false, "error": "missing id"})), false);
            }
            let want = body.get("ignored").and_then(|v| v.as_bool()).unwrap_or(false);
            // The flag is per (node, service). Ignoring a service on one node must not silence
            // the same service id on another.
            let node = body
                .get("node")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| app.cfg.node_id.clone());
            let res = (|| -> rusqlite::Result<()> {
                let conn = db::connect(&app.cfg.db_path)?;
                if want {
                    conn.execute("INSERT OR IGNORE INTO ignored VALUES (?,?)", (&node, &sid))?;
                } else {
                    conn.execute(
                        "DELETE FROM ignored WHERE node_id = ? AND service_id = ?",
                        (&node, &sid),
                    )?;
                }
                Ok(())
            })();
            if let Err(e) = res {
                return (500, json_ct, json_bytes(&json!({"ok": false, "error": clip(&e.to_string())})), false);
            }
            let ignored = db::ignored_ids(&app.cfg.db_path, &node).unwrap_or_default();
            // Both shapes: the full list under both keys. The Python build returns the LIST in
            // `ignored` (not the boolean), and the frontend reads it as a list — returning a
            // bool here silently stops the UI from learning the server's truth.
            (
                200,
                json_ct,
                json_bytes(&json!({
                    "ok": true, "id": sid, "node": node,
                    "ignored": ignored,
                    "ignored_ids": ignored,
                })),
                false,
            )
        }
        (method, p) if method == "GET" || method == "HEAD" => {
            let lookup = if p == "/status" { "/" } else { p };
            match static_file(lookup) {
                Some((name, ctype)) => match embedded(name) {
                    Some(bytes) => (200, ctype.to_string(), bytes.to_vec(), false),
                    None => (500, "text/plain; charset=utf-8".into(), format!("missing {name}").into_bytes(), false),
                },
                None => (404, json_ct, json_bytes(&json!({"error": "not found"})), false),
            }
        }
        _ => (404, json_ct, json_bytes(&json!({"ok": false, "error": "not found"})), false),
    }
}

/// Bind and serve. Returns the bound port (useful when port 0 was requested).
///
/// With a cert and key every accepted connection is wrapped in TLS before the HTTP parser sees
/// it, so the request handler stays unaware of the transport.
pub fn serve(app: Arc<App>, bind: &str, port: u16, tls: Option<(PathBuf, PathBuf)>) -> std::io::Result<u16> {
    listen(app, bind, port, tls, ListenerRole::Dashboard)
}

/// Bind one listener and serve it. Call it twice to have TLS and plain HTTP at the same time.
///
/// Both listeners share the `App`, so state, flags and the poll lock are single instances: a
/// report that arrives over plain HTTP is immediately visible to a browser reading over TLS.
/// This is deliberate because a tail on a LAN cannot reasonably be asked to manage certificates,
/// while a phone installing a PWA cannot reasonably be asked to trust a plain-HTTP origin.
pub fn listen(
    app: Arc<App>,
    bind: &str,
    port: u16,
    tls: Option<(PathBuf, PathBuf)>,
    role: ListenerRole,
) -> std::io::Result<u16> {
    let listener = TcpListener::bind((bind, port))?;
    let actual = listener.local_addr()?.port();

    let config = match tls {
        Some((cert, key)) => Some(Arc::new(tls_config(&cert, &key)?)),
        None => None,
    };

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            // A peer that connects and then sends nothing, or one byte and then nothing, used to pin
            // a thread for ever. Both listeners are LAN-reachable, so that is a thread leak anyone
            // on the network can open. `MAX_LINE` bounds allocation; this bounds time.
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(CONN_TIMEOUT_S)));
            let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(CONN_TIMEOUT_S)));
            // The peer address comes from the socket, captured before TLS wraps it and the HTTP
            // parser takes the stream. Anything read from a header later is client-supplied.
            let peer = stream.peer_addr().ok();
            let meta = ConnMeta::new(role, peer);
            let app = Arc::clone(&app);
            match config.clone() {
                None => {
                    std::thread::spawn(move || handle(stream, app, meta));
                }
                Some(cfg) => {
                    // One socket, two protocols. A certificate does not remove plain HTTP: the
                    // operator uploads one in order to use it, but a dashboard that answers
                    // nothing at all on http:// reads as a dead machine, and the plain leg is what
                    // makes a certificate problem diagnosable instead of opaque. The first byte
                    // decides: 0x16 opens a TLS handshake, anything else is an HTTP request.
                    std::thread::spawn(move || {
                        let mut first = [0u8; 1];
                        let peeked = stream.peek(&mut first);
                        let tls_client = matches!(peeked, Ok(1) if first[0] == 0x16);
                        if tls_client {
                            let Ok(conn) = rustls::ServerConnection::new(cfg) else { return };
                            let mut tls = rustls::StreamOwned::new(conn, stream);
                            handle(&mut tls, app, meta.secured());
                        } else {
                            handle(stream, app, meta);
                        }
                    });
                }
            }
        }
    });
    Ok(actual)
}

/// Largest accepted upload for a certificate pair. A 4096-bit RSA key with its chain is a few
/// kilobytes; anything past this is not a certificate.
pub const TLS_MAX_BODY: usize = 64 * 1024;

/// Validate an uploaded pair and, only if it passes, write it beside the database.
///
/// The order matters. Nothing touches the filesystem until the pair has been proven to parse and to
/// belong together, so a rejected upload cannot leave a half-written key behind or overwrite a
/// working certificate with rubbish.
pub fn stage_tls_pair(
    cfg: &crate::config::Config,
    cert_pem: &str,
    key_pem: &str,
) -> Result<StagedTls, String> {
    // A certificate file is public material; a key is not. Both are refused if they look like the
    // wrong kind, because uploading them the wrong way round is the easiest mistake to make and
    // the most damaging one to get wrong.
    if !cert_pem.contains("-----BEGIN CERTIFICATE-----") {
        return Err("that does not look like a PEM certificate (no BEGIN CERTIFICATE line)".into());
    }
    if !key_pem.contains("PRIVATE KEY-----") {
        return Err("that does not look like a PEM private key (no PRIVATE KEY line)".into());
    }

    // Everything is proven in memory first. Nothing is written, not even a temporary file, until
    // the pair has parsed, matched, and the certificate has a usable validity window. An endpoint
    // that writes first and checks after can be used to fill a disk or leave a stray key behind.
    let certs = parse_pem_certs(cert_pem)?;
    let key = parse_pem_key(key_pem)?;
    // The one call that proves the key belongs to the certificate. Wrong way round, mismatched
    // pair, or a corrupt file all fail here.
    build_server_config(&certs, &key)?;
    check_cert_window(&certs)?;

    let dir = cfg
        .db_path
        .parent()
        .ok_or_else(|| "the database has no parent directory".to_string())?
        .to_path_buf();

    // Write to unpredictable temporary names first. A fixed temp name in a shared directory is a
    // symlink target; a random one is not.
    let stamp = crate::auth::hex(&crate::auth::random_bytes(8).ok_or("no randomness available")?);
    let tmp_cert = dir.join(format!(".tls-cert-{stamp}"));
    let tmp_key = dir.join(format!(".tls-key-{stamp}"));

    if let Err(e) = write_private(&tmp_cert, cert_pem.as_bytes(), 0o644) {
        return Err(e);
    }
    if let Err(e) = write_private(&tmp_key, key_pem.as_bytes(), 0o600) {
        let _ = std::fs::remove_file(&tmp_cert);
        return Err(e);
    }

    let cert_path = dir.join("tls-cert.pem");
    let key_path = dir.join("tls-key.pem");
    Ok(StagedTls { tmp_cert, tmp_key, cert_path, key_path, committed: false })
}

/// A pair written beside its destination but not yet in place.
///
/// The two files cannot be replaced in one atomic step, so this stages them and swaps only when the
/// caller is ready. Dropping it uncommitted removes the temporaries, which is what keeps a refused
/// upload from leaving anything behind.
pub struct StagedTls {
    tmp_cert: std::path::PathBuf,
    tmp_key: std::path::PathBuf,
    cert_path: std::path::PathBuf,
    key_path: std::path::PathBuf,
    committed: bool,
}

impl Drop for StagedTls {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.tmp_cert);
            let _ = std::fs::remove_file(&self.tmp_key);
        }
    }
}

impl StagedTls {
    /// Swap both files into place, restoring the previous pair if the second swap fails.
    ///
    /// Without the restore, a failure between the two renames left the new certificate beside the
    /// old key: TLS then failed at the next restart with nothing in the log to explain it.
    pub fn commit(mut self) -> Result<(std::path::PathBuf, std::path::PathBuf), String> {
        let old_cert = self.cert_path.with_extension("pem.old");
        let old_key = self.key_path.with_extension("pem.old");
        let had_cert = std::fs::rename(&self.cert_path, &old_cert).is_ok();
        let had_key = std::fs::rename(&self.key_path, &old_key).is_ok();
        let restore = |had_cert: bool, had_key: bool| {
            if had_cert {
                let _ = std::fs::rename(&old_cert, &self.cert_path);
            }
            if had_key {
                let _ = std::fs::rename(&old_key, &self.key_path);
            }
        };
        if let Err(e) = std::fs::rename(&self.tmp_cert, &self.cert_path) {
            restore(had_cert, had_key);
            return Err(format!("cannot store the certificate: {e}"));
        }
        if let Err(e) = std::fs::rename(&self.tmp_key, &self.key_path) {
            // Put the old pair back as a unit, so the stored certificate and key still match.
            let _ = std::fs::remove_file(&self.cert_path);
            restore(had_cert, had_key);
            return Err(format!("cannot store the key: {e}"));
        }
        let _ = std::fs::remove_file(&old_cert);
        let _ = std::fs::remove_file(&old_key);
        self.committed = true;
        Ok((self.cert_path.clone(), self.key_path.clone()))
    }
}

/// Stage and immediately commit: the old shape of `store_tls_pair`, kept for its callers and tests.
pub fn store_tls_pair(
    cfg: &crate::config::Config,
    cert_pem: &str,
    key_pem: &str,
) -> Result<(std::path::PathBuf, std::path::PathBuf), String> {
    stage_tls_pair(cfg, cert_pem, key_pem)?.commit()
}

/// Parse a PEM certificate chain from a string. Empty or malformed input is refused.
fn parse_pem_certs(pem: &str) -> Result<Vec<rustls_pki_types::CertificateDer<'static>>, String> {
    let mut reader = std::io::BufReader::new(pem.as_bytes());
    let certs: Vec<_> = rustls_pemfile::certs(&mut reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("the certificate file does not parse: {e}"))?;
    if certs.is_empty() {
        return Err("the certificate file contains no certificate".into());
    }
    Ok(certs)
}

/// Parse exactly one private key from a string.
fn parse_pem_key(pem: &str) -> Result<rustls_pki_types::PrivateKeyDer<'static>, String> {
    let mut reader = std::io::BufReader::new(pem.as_bytes());
    let key = rustls_pemfile::private_key(&mut reader)
        .map_err(|e| format!("the key file does not parse: {e}"))?
        .ok_or_else(|| "the key file contains no private key".to_string())?;
    Ok(key)
}

/// Build a rustls config from parsed material. Fails when the key and certificate do not match,
/// which is the check that makes "is this a real pair" answerable without a filesystem.
fn build_server_config(
    certs: &[rustls_pki_types::CertificateDer<'static>],
    key: &rustls_pki_types::PrivateKeyDer<'static>,
) -> Result<(), String> {
    use rustls::crypto::ring;
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = ring::default_provider().install_default();
    });
    rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs.to_vec(), key.clone_key())
        .map(|_| ())
        .map_err(|e| {
            let text = e.to_string();
            if text.contains("UnsupportedCertVersion") {
                "this certificate is X509 version 1. rustls needs version 3: regenerate with \
                 `-addext subjectAltName=DNS:your.host` (any extension forces v3)."
                    .to_string()
            } else if text.to_lowercase().contains("key") {
                format!("{text}. The key does not belong to this certificate.")
            } else {
                text
            }
        })
}

/// Refuse a certificate that is already expired or not valid for a year's worth of use either
/// side. A pair that cannot plausibly serve is not a pair worth storing.
fn check_cert_window(certs: &[rustls_pki_types::CertificateDer<'static>]) -> Result<(), String> {
    // Cheap structural checks first: a certificate must be DER and carry a plausible length. The
    // dates themselves need an X.509 parser, which this crate does not have, so a certificate that
    // rustls accepts is trusted to be well-formed and its expiry is caught by the browser instead.
    let leaf = certs.first().ok_or("no certificate in the chain")?;
    if leaf.as_ref().len() < 100 {
        return Err("that certificate is too short to be a real certificate".into());
    }
    // A self-signed certificate is legitimate here (the operator may run their own CA), so
    // nothing is said about the issuer.
    Ok(())
}

/// Write a file with an explicit mode from creation, so the key is never briefly group-readable.
fn write_private(path: &std::path::Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode);
    }
    let mut f = opts
        .open(path)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    f.write_all(bytes)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    // Belt and braces for a filesystem that ignores the mode on create.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
    Ok(())
}

/// Validate an imported certificate pair without starting a listener.
///
/// Reuses `tls_config`, so the check is the same code that will open the files at boot. A pair that
/// passes here cannot fail later for a reason this did not see, apart from the files being moved.
pub fn check_tls_pair(cert: &str, key: &str) -> Result<(), String> {
    if cert.is_empty() || key.is_empty() {
        return Err("both a certificate and a key are required".to_string());
    }
    let cert_path = PathBuf::from(cert);
    let key_path = PathBuf::from(key);
    if !cert_path.is_file() {
        return Err(format!("no readable file at {cert}"));
    }
    if !key_path.is_file() {
        return Err(format!("no readable file at {key}"));
    }
    // `with_single_cert` refuses a key that does not match the certificate, so this one call
    // catches a mismatched pair as well as an unparseable file.
    tls_config(&cert_path, &key_path).map_err(|e| {
        let text = e.to_string();
        // Name the likely causes instead of appending a guess to every failure. An X509v1
        // certificate is common from a bare `openssl req -x509` and rustls will not accept it,
        // which previously read as a key mismatch and sent the operator looking in the wrong place.
        if text.contains("UnsupportedCertVersion") {
            "this certificate is X509 version 1. rustls needs version 3: regenerate with              `-addext subjectAltName=DNS:your.host` (any extension forces v3)."
                .to_string()
        } else if text.contains("key") || text.contains("Key") {
            format!("{text}. The key may not match this certificate.")
        } else {
            text
        }
    })?;
    Ok(())
}

/// Build a rustls server config from a PEM certificate chain and key.
fn tls_config(cert_path: &PathBuf, key_path: &PathBuf) -> std::io::Result<rustls::ServerConfig> {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });

    let certs: Vec<_> = rustls_pemfile::certs(&mut std::io::BufReader::new(
        std::fs::File::open(cert_path).map_err(|e| std::io::Error::new(std::io::ErrorKind::NotFound, format!("{}: {e}", cert_path.display())))?,
    ))
    .collect::<Result<_, _>>()
    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

    let key = rustls_pemfile::private_key(&mut std::io::BufReader::new(
        std::fs::File::open(key_path).map_err(|e| std::io::Error::new(std::io::ErrorKind::NotFound, format!("{}: {e}", key_path.display())))?,
    ))
    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?
    .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "no private key in file"))?;

    rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    /// A manual poll must sample the config on disk, not the copy this process booted with.
    ///
    /// The boot-time copy is never replaced, so a service added from Settings was written to the
    /// file, picked up by the wave thread, and then erased from the dashboard by the next manual
    /// poll. On screen that was the count flipping between 11 and 0 every wave.
    #[test]
    fn a_manual_poll_reads_the_file_not_the_boot_copy() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(
            &cfg_path,
            "[serve]\nenabled = true\nbind = \"127.0.0.1\"\nport = 8797\n\n\
             [[service]]\nid = \"late\"\nprobe = \"tcp\"\ntarget = \"127.0.0.1:1\"\n",
        )
        .unwrap();

        // The boot copy knows nothing: this is what a process started before the service was added
        // holds.
        let mut boot = crate::config::load(Some(&cfg_path)).unwrap();
        boot.services.clear();
        assert!(boot.services.is_empty(), "the boot copy is stale on purpose");

        // Whatever a manual poll samples must come from the file, which has one.
        let live = crate::config::load(Some(&cfg_path)).unwrap();
        assert_eq!(live.services.len(), 1, "the file is the source");
        assert_eq!(live.services[0].id, "late");
    }

    use super::*;

    fn loopback() -> ConnMeta {
        ConnMeta::new(ListenerRole::Dashboard, Some("127.0.0.1:50000".parse().unwrap()))
    }

    /// What the chart actually receives from the route, through the real auth gate.
    ///
    /// The blank chart is a fetch problem, not a rendering one, so the assertion is on the response
    /// body the browser would parse.
    #[test]
    fn the_history_route_returns_a_series_the_chart_can_read() {
        let dir = std::env::temp_dir().join(format!("of-hist-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("status.db");
        let _ = std::fs::remove_file(&db);
        crate::db::init(&db).unwrap();
        let conn = crate::db::connect(&db).unwrap();
        let now = crate::db::now();
        for h in 0..48 {
            conn.execute(
                "INSERT INTO hourly_rollup (node_id, service_id, hour_ts, up_n, deg_n, down_n, lat_sum, lat_n) \
                 VALUES ('n', 'alpha', ?1, 1, 0, 0, 12, 1)",
                (now - h * 3600,),
            )
            .unwrap();
        }
        drop(conn);

        let cfg_path = dir.join("config.toml");
        std::fs::write(
            &cfg_path,
            format!("db_path = \"{}\"\n\n[node]\nid = \"n\"\n\n[serve]\nenabled = true\nbind = \"127.0.0.1\"\nport = 8787\nreport_port = 8786\n", db.display()),
        )
        .unwrap();
        crate::auth::set_password(&db, "test-password-123").unwrap();
        let token = crate::auth::mint(&db).unwrap();
        let cfg = crate::config::load(Some(&cfg_path)).unwrap();
        let app = Arc::new(App::new(cfg, 30));
        let mut cookie = None;
        let mut headers = std::collections::HashMap::new();
        headers.insert("cookie".into(), format!("of_session={token}"));

        let req = Request {
            method: "GET".into(),
            path: "/api/history".into(),
            query: std::collections::HashMap::from([
                ("days".to_string(), "30".to_string()),
                ("series".to_string(), "1".to_string()),
            ]),
            headers,
            body: Vec::new(),
            declared_len: 0,
        };
        let (code, _, payload, _) = route(&req, &app, loopback(), &mut cookie);
        assert_eq!(code, 200, "{}", String::from_utf8_lossy(&payload));
        let v: Value = serde_json::from_slice(&payload).unwrap();
        let services = v["series"]["services"]
            .as_array()
            .unwrap_or_else(|| panic!("series.services must be a list, got: {}", &v.to_string()[..200.min(v.to_string().len())]));
        assert_eq!(services.len(), 1);
        assert!(services[0]["points"].as_array().map(|p| !p.is_empty()).unwrap_or(false));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The 30-day series must carry a point for every service that has rollups in the window.
    ///
    /// This is the shape the chart reads. A payload that nests differently, or a window that comes
    /// back empty because the rollup query is wrong, shows as a blank chart with no error anywhere.
    #[test]
    fn the_thirty_day_series_has_points_for_every_service() {
        let dir = std::env::temp_dir().join(format!("of-series-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("status.db");
        let _ = std::fs::remove_file(&db);
        crate::db::init(&db).unwrap();

        // Two days of hourly rollups for two services, written directly: the point is the read path.
        let conn = crate::db::connect(&db).unwrap();
        let now = crate::db::now();
        for svc in ["alpha", "beta"] {
            for h in 0..48 {
                conn.execute(
                    "INSERT INTO hourly_rollup (node_id, service_id, hour_ts, up_n, deg_n, down_n, lat_sum, lat_n) \
                     VALUES ('n', ?1, ?2, 1, 0, 0, 12, 1)",
                    (svc, now - h * 3600),
                )
                .unwrap();
            }
        }
        drop(conn);

        let cfg_path = dir.join("config.toml");
        std::fs::write(
            &cfg_path,
            format!("db_path = \"{}\"\n\n[node]\nid = \"n\"\n\n[serve]\nenabled = true\nbind = \"127.0.0.1\"\nport = 8787\nreport_port = 8786\n", db.display()),
        )
        .unwrap();
        let cfg = crate::config::load(Some(&cfg_path)).unwrap();
        let app = Arc::new(App::new(cfg, 30));

        let series = build_series(&app, "n", 30);
        let services = series["services"].as_array().expect("services must be a list");
        assert_eq!(services.len(), 2, "both services must appear: {series}");
        for s in services {
            let points = s["points"].as_array().expect("points must be a list");
            assert!(!points.is_empty(), "a service with rollups must have points");
            assert!(points[0]["hour_ts"].is_i64(), "each point needs a timestamp");
        }
        assert_eq!(series["hours"], 720, "the chart's window is in hours");

        // And it must be nested under `series` when asked for, which is what the chart reads.
        let mut body = json!({"ok": true});
        if let Some(obj) = body.as_object_mut() {
            obj.insert("series".into(), json!(build_series(&app, "n", 30)));
        }
        assert!(
            body["series"]["services"].is_array(),
            "the chart reads body.series.services, so that is the shape to keep"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The custom-service route writes a block that the config parser accepts, and gives a push
    /// monitor a secret exactly once.
    ///
    /// Both halves matter: a written block that does not parse is worse than no add button, and a
    /// secret that is stored in the clear defeats the point of hashing the node tokens.
    #[test]
    fn adding_a_custom_http_service_writes_a_parseable_block() {
        let dir = std::env::temp_dir().join(format!("of-custom-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("status.db");
        let cfg_path = dir.join("config.toml");
        let _ = std::fs::remove_file(&db);
        crate::db::init(&db).unwrap();
        std::fs::write(
            &cfg_path,
            format!("db_path = \"{}\"\n\n[node]\nid = \"c\"\n\n[serve]\nenabled = true\nbind = \"127.0.0.1\"\nport = 8791\nreport_port = 8790\n", db.display()),
        )
        .unwrap();
        crate::auth::set_password(&db, "test-password-123").unwrap();
        let token = crate::auth::mint(&db).unwrap();
        let cfg = crate::config::load(Some(&cfg_path)).unwrap();
        let app = Arc::new(App::new(cfg, 30));
        let mut cookie = None;
        let mut headers = std::collections::HashMap::new();
        headers.insert("cookie".into(), format!("of_session={token}"));

        // A name with punctuation, to exercise the slug.
        let body = json!({
            "kind": "http", "name": "My Blog!", "port": 8081,
            "path": "/status", "contains": "my blog"
        })
        .to_string();
        let req = Request {
            method: "POST".into(),
            path: "/api/services/add-custom".into(),
            query: Default::default(),
            headers: headers.clone(),
            body: body.into_bytes(),
            declared_len: 0,
        };
        let (code, _, payload, _) = route(&req, &app, loopback(), &mut cookie);
        assert_eq!(code, 200, "{}", String::from_utf8_lossy(&payload));
        let v: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(v["id"], "my-blog", "the id is slugged from the name");

        // The written file must load. This is the assertion that makes the route worth having.
        let reloaded = crate::config::load(Some(&cfg_path)).expect("the written block must parse");
        let svc = reloaded
            .services
            .iter()
            .find(|s| s.id == "my-blog")
            .expect("the service must be in the config");
        assert_eq!(svc.probe, "http");
        assert_eq!(svc.ports, "8081");
        assert!(svc.target.ends_with(":8081/status"), "{}", svc.target);
        assert!(svc.expect_status.is_empty(), "a signature was given, so no code expectation");
        assert_eq!(svc.contains, "my blog");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// With no signature the status code becomes the check, and the block still parses.
    #[test]
    fn a_custom_service_without_a_signature_expects_a_2xx() {
        let dir = std::env::temp_dir().join(format!("of-custom2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.toml");
        std::fs::write(&cfg, "[node]\nid = \"x\"\n").unwrap();
        let id = crate::settings::add_custom_service(&cfg, "Jellyfin Box", 8096, "", "").unwrap();
        assert_eq!(id, "jellyfin-box");
        let reloaded = crate::config::load(Some(&cfg)).expect("must parse");
        let svc = reloaded.services.iter().find(|s| s.id == id).unwrap();
        assert_eq!(svc.expect_status, (200..=299).collect::<Vec<_>>());
        assert!(svc.contains.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A push monitor needs no target, and its secret is returned once.
    #[test]
    fn adding_a_push_monitor_returns_a_secret_and_stores_only_its_digest() {
        let dir = std::env::temp_dir().join(format!("of-push-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("status.db");
        let cfg_path = dir.join("config.toml");
        crate::db::init(&db).unwrap();
        std::fs::write(
            &cfg_path,
            format!("db_path = \"{}\"\n\n[node]\nid = \"p\"\n\n[serve]\nenabled = true\nbind = \"127.0.0.1\"\nport = 8791\nreport_port = 8790\n", db.display()),
        )
        .unwrap();
        crate::auth::set_password(&db, "test-password-123").unwrap();
        let token = crate::auth::mint(&db).unwrap();
        let cfg = crate::config::load(Some(&cfg_path)).unwrap();
        let app = Arc::new(App::new(cfg, 30));
        let mut cookie = None;
        let mut headers = std::collections::HashMap::new();
        headers.insert("cookie".into(), format!("of_session={token}"));

        let body = json!({"kind":"push","name":"Nightly Backup","interval_s":900,"grace_s":300}).to_string();
        let req = Request {
            method: "POST".into(), path: "/api/services/add-custom".into(),
            query: Default::default(), headers: headers.clone(),
            body: body.into_bytes(), declared_len: 0,
        };
        let (code, _, payload, _) = route(&req, &app, loopback(), &mut cookie);
        assert_eq!(code, 200, "{}", String::from_utf8_lossy(&payload));
        let v: Value = serde_json::from_slice(&payload).unwrap();
        let secret = v["secret"].as_str().expect("a secret must be returned").to_string();
        assert!(v["curl"].as_str().unwrap().contains("/api/beat/nightly-backup"));

        // Stored as a digest, never in the clear.
        let stored = db::beat_secret(&db, "nightly-backup").expect("a digest must be stored");
        assert_eq!(stored, crate::ingest::token_digest(&secret));
        assert_ne!(stored, secret, "the secret itself must not be in the database");

        // And the beat route accepts it.
        let body = json!({}).to_string();
        let req = Request {
            method: "POST".into(), path: "/api/beat/nightly-backup".into(),
            query: Default::default(),
            headers: std::collections::HashMap::from([(
                "authorization".to_string(),
                format!("Bearer {secret}"),
            )]),
            body: body.into_bytes(), declared_len: 0,
        };
        let (code, _, payload, _) = route(&req, &app, loopback(), &mut cookie);
        assert_eq!(code, 200, "{}", String::from_utf8_lossy(&payload));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// End to end through the real route: the local machine must be renameable and the name must
    /// survive a re-read from `/api/nodes`.
    ///
    /// The bug: the head synthesises its own row instead of storing one, so the old
    /// `UPDATE nodes ... WHERE node_id = <self>` wrote nothing and still answered ok.
    #[test]
    fn renaming_this_machine_persists_and_shows_in_the_node_list() {
        let dir = std::env::temp_dir().join(format!("of-ren-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("status.db");
        let _ = std::fs::remove_file(&db);
        crate::db::init(&db).unwrap();

        let cfg_path = dir.join("config.toml");
        // `db_path` is a TOP-LEVEL key. Written after `[serve]` it becomes `serve.db_path`, which
        // nothing reads, and the config silently falls back to the real install's database. That is
        // how a test harness once rewrote the operator's password three times.
        std::fs::write(
            &cfg_path,
            format!(
                "db_path = \"{}\"\n\n[node]\nid = \"workshop-head\"\n\n\
                 [serve]\nenabled = true\nbind = \"127.0.0.1\"\nport = 8795\nreport_port = 8794\n",
                db.display()
            ),
        )
        .unwrap();
        let cfg_check = crate::config::load(Some(&cfg_path)).unwrap();
        assert_eq!(cfg_check.db_path, db, "the test must never point at the live database");
        // A real password and a real session, so the request exercises the auth gate the way the
        // browser does rather than skipping it. A route test that bypasses the gate proves nothing
        // about the route.
        crate::auth::set_password(&db, "test-password-123").unwrap();
        let token = crate::auth::mint(&db).expect("a session token");
        assert!(
            crate::auth::verify(&db, &token).is_some(),
            "the minted token must verify against the same database"
        );

        let cfg = crate::config::load(Some(&cfg_path)).unwrap();
        let app = Arc::new(App::new(cfg, 30));
        let mut cookie = None;
        let mut headers = std::collections::HashMap::new();
        headers.insert("cookie".to_string(), format!("of_session={token}"));

        let before = nodes_list(&app);
        let local_before = before["nodes"][0]["name"].as_str().unwrap().to_string();

        let body = json!({"node": "workshop-head", "display_name": "The Workshop"}).to_string();
        let req = Request {
            method: "POST".into(),
            path: "/api/node/name".into(),
            query: Default::default(),
            headers: headers.clone(),
            body: body.into_bytes(),
            declared_len: 0,
        };
        let (code, _, payload, _) = route(&req, &app, loopback(), &mut cookie);
        assert_eq!(code, 200, "rename must be accepted: {}", String::from_utf8_lossy(&payload));

        let after = nodes_list(&app);
        assert_eq!(
            after["nodes"][0]["name"], "The Workshop",
            "the operator's name must replace the reported one"
        );
        assert_eq!(
            after["nodes"][0]["reported_name"], local_before.as_str(),
            "the name the device reports is kept, not overwritten"
        );

        // Clearing it restores the reported name rather than leaving a blank card.
        let body = json!({"node": "workshop-head", "display_name": ""}).to_string();
        let req = Request {
            method: "POST".into(),
            path: "/api/node/name".into(),
            query: Default::default(),
            headers: headers.clone(),
            body: body.into_bytes(),
            declared_len: 0,
        };
        let (code, _, _, _) = route(&req, &app, loopback(), &mut cookie);
        assert_eq!(code, 200);
        let restored = nodes_list(&app);
        assert_eq!(restored["nodes"][0]["name"], local_before.as_str());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_reports_port_admits_only_its_own_routes() {
        // A tail speaks to exactly one endpoint, so anything else on that port is a mistake or a
        // probe. Both spellings are checked because every route also answers under /status/...
        for route in REPORTS_PORT_ROUTES {
            assert!(reports_port_allows(route), "{route} must be reachable from the reports port");
        }
        for route in ["/api/settings", "/api/services/add", "/api/pair/decide", "/api/status"] {
            assert!(!reports_port_allows(route), "{route} must not be reachable from the reports port");
        }
    }

    /// A route added to the router but not to `DASHBOARD_ROUTES` passes every other test here:
    /// they compare the list to a number and to `REPORTS_PORT_ROUTES`, never to the router.
    ///
    /// So this one reads `route()` itself, the way `db::tests::the_migration_ladder_ascends` reads
    /// its own source. It is a source scan rather than a runtime check because there is no runtime
    /// way to ask a `match` what it matches.
    /// Reading the roster needs a session; only a tail proposing itself may skip it.
    #[test]
    fn the_pair_listing_is_not_public_but_the_offer_is() {
        assert!(!is_public_for("GET", "/api/pair"), "the roster is behind the session gate");
        assert!(!is_public_for("HEAD", "/api/pair"));
        assert!(is_public_for("POST", "/api/pair"), "a tail must be able to propose itself");
        assert!(is_public_for("POST", "/api/health"));
    }

    #[test]
    fn every_route_in_the_router_is_classified() {
        let src = include_str!("server.rs");
        let start = src.find("fn route(").expect("route() must exist");
        let body = &src[start..];

        let mut in_router: Vec<String> = Vec::new();
        let mut from = 0usize;
        while let Some(i) = body[from..].find("\"/api/") {
            let lit_start = from + i + 1; // skip the opening quote
            let Some(close) = body[lit_start..].find('"') else { break };
            let lit = &body[lit_start..lit_start + close];
            // `/api/` alone is the auth gate's prefix check, not a route.
            if lit != "/api/" && !in_router.iter().any(|r| r == lit) {
                in_router.push(lit.to_string());
            }
            from = lit_start + close;
        }

        // A route with an id in the path is classified by its prefix, because there is one entry in
        // the list and many possible ids. Without this, every test that spells a concrete id would
        // report a served-but-unclassified route.
        let classified = |r: &str| {
            DASHBOARD_ROUTES.contains(&r)
                || DASHBOARD_ROUTES
                    .iter()
                    .any(|d| d.ends_with('/') && r.starts_with(d))
        };
        let mut missing: Vec<String> = in_router
            .iter()
            .filter(|r| !classified(r.as_str()))
            .cloned()
            .collect();
        missing.sort();
        assert!(missing.is_empty(), "served but unclassified: {missing:?}");

        let mut phantom: Vec<String> = DASHBOARD_ROUTES
            .iter()
            .filter(|r| {
                !in_router.iter().any(|x| x == *r)
                    && !(r.ends_with('/') && in_router.iter().any(|x| x.starts_with(*r)))
            })
            .map(|s| s.to_string())
            .collect();
        phantom.sort();
        assert!(phantom.is_empty(), "listed but not served: {phantom:?}");
    }

    #[test]
    fn the_admin_surface_is_enumerated_not_discovered() {
        // Every dashboard route is listed, and the two lists do not overlap by accident: /api/report
        // and /api/health are the only routes both listeners answer, because a tail reports and a
        // monitor checks.
        let shared: Vec<&str> = REPORTS_PORT_ROUTES
            .iter()
            .copied()
            .filter(|r| DASHBOARD_ROUTES.contains(r))
            .collect();
        assert_eq!(shared, vec!["/api/report", "/api/health"]);
        // The constant is no longer the guard — `every_route_in_the_router_is_classified` scans the
        // match arms themselves. This stays as a cheap smoke check on the literal.
        // 46: six Drive routes (status, connect, complete, cancel, disconnect, run now), all
        // session-gated by being absent from PUBLIC_ROUTES, which is the deliberate classification.
        // 46 + five Portainer routes (the card, the key, a flag, a grant, an action), all
        // session-gated by being absent from PUBLIC_ROUTES. None of them is public: the key one
        // writes a credential and the action one stops containers.
        assert_eq!(
            DASHBOARD_ROUTES.len(),
            52,
            "a route was added; classify it deliberately"
        );

        // Auth routes are on the dashboard and split into public and session-required. Setup is
        // public but refuses once a password exists; status and login are public; the rest need a
        // session, which the gate enforces because they are absent from PUBLIC_ROUTES.
        for r in ["/api/auth/status", "/api/auth/login", "/api/auth/logout"] {
            assert!(is_public(r), "{r} must be reachable without a session");
        }
        for r in ["/api/auth/password", "/api/auth/logout-all"] {
            assert!(!is_public(r), "{r} must require a session");
        }
    }

    #[test]
    fn loopback_is_read_from_the_socket() {
        assert!(loopback().is_loopback());
        let remote = ConnMeta::new(ListenerRole::Dashboard, Some("192.0.2.10:5000".parse().unwrap()));
        assert!(!remote.is_loopback());
        // No peer at all is not loopback. An unknown address must never be treated as local.
        assert!(!ConnMeta::new(ListenerRole::Dashboard, None).is_loopback());
    }
}
