//! SQLite storage: schema v2, composite (node_id, service_id) keys, WAL.
//!
//! Every table carries node_id from the first commit so push nodes need no migration later.
//! The schema string here is byte-identical to statushub/db.py so an existing database opens
//! with no migration at all.

use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const SCHEMA_VERSION: i64 = 13;
pub const RAW_RETENTION_S: i64 = 86_400; // 24 h of per-check rows
pub const ROLLUP_RETENTION_S: i64 = 2_592_000; // 30 days of hourly counters

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS schema_version (
    version    INTEGER NOT NULL,
    applied_ts INTEGER NOT NULL
);

-- Operator credentials. Created here as well as in the v10 migration because a fresh database
-- stamps the current version without running the ladder, so a table that only exists in the
-- migration is a table new installs never get.
CREATE TABLE IF NOT EXISTS settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL DEFAULT ''
);

-- A push monitor's evidence. One row per service: the epoch of the last beat it announced.
--
-- No history: the question is only "when did it last speak", and keeping every beat would grow a
-- table for a cron job that runs every minute to no purpose. The compare-and-record is what proves
-- liveness, so the newest value is all that is ever read.
CREATE TABLE IF NOT EXISTS push_beats (
    service_id    TEXT PRIMARY KEY,
    last_beat_ts  INTEGER NOT NULL DEFAULT 0,
    beats         INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS service_checks (
    node_id    TEXT    NOT NULL,
    service_id TEXT    NOT NULL,
    timestamp  INTEGER NOT NULL,          -- head arrival: buckets and incidents use this
    status     TEXT    NOT NULL,
    detail     TEXT    NOT NULL,
    latency_ms INTEGER NOT NULL,
    observed_at INTEGER NOT NULL DEFAULT 0 -- tail's own clock: the idempotency key
);
CREATE INDEX IF NOT EXISTS idx_checks_node_time ON service_checks (node_id, service_id, timestamp);

CREATE TABLE IF NOT EXISTS service_state (
    ports TEXT NOT NULL DEFAULT '',
    addr  TEXT NOT NULL DEFAULT '', 
    node_id     TEXT    NOT NULL,
    service_id  TEXT    NOT NULL,
    state       TEXT    NOT NULL DEFAULT 'up',
    fails       INTEGER NOT NULL DEFAULT 0,
    since_ts    INTEGER NOT NULL DEFAULT 0,
    name        TEXT    NOT NULL DEFAULT '',
    grp         TEXT    NOT NULL DEFAULT '',
    last_detail TEXT    NOT NULL DEFAULT '',
    ram_mb      REAL    NOT NULL DEFAULT 0,
    PRIMARY KEY (node_id, service_id)
);

CREATE TABLE IF NOT EXISTS incidents (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    node_id     TEXT    NOT NULL,
    service_id  TEXT    NOT NULL,
    name        TEXT    NOT NULL,
    grp         TEXT    NOT NULL,
    started_ts  INTEGER NOT NULL,
    ended_ts    INTEGER,
    last_detail TEXT    NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_inc_started ON incidents (started_ts);
CREATE INDEX IF NOT EXISTS idx_inc_open ON incidents (node_id, service_id, ended_ts);

CREATE TABLE IF NOT EXISTS hourly_rollup (
    node_id    TEXT    NOT NULL,
    service_id TEXT    NOT NULL,
    hour_ts    INTEGER NOT NULL,
    up_n       INTEGER NOT NULL DEFAULT 0,
    deg_n      INTEGER NOT NULL DEFAULT 0,
    down_n     INTEGER NOT NULL DEFAULT 0,
    lat_sum    INTEGER NOT NULL DEFAULT 0,
    lat_n      INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (node_id, service_id, hour_ts)
);

-- A tail asks to join; the head approves. Storing the request separately from `nodes` means an
-- unapproved machine is not a known node, so it cannot report until someone says yes.
CREATE TABLE IF NOT EXISTS pair_requests (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    node_id       TEXT    NOT NULL,
    name          TEXT    NOT NULL DEFAULT '',
    token_sha256  TEXT    NOT NULL DEFAULT '',
    address       TEXT    NOT NULL DEFAULT '',
    interval_s    INTEGER NOT NULL DEFAULT 30,
    requested_ts  INTEGER NOT NULL DEFAULT 0,
    status        TEXT    NOT NULL DEFAULT 'pending'
);

-- A Telegram chat that messaged the bot, and whether the operator trusts it. The token itself
-- lives in `settings`, because this table is about who may receive alerts, not how to send them.
CREATE TABLE IF NOT EXISTS telegram_chats (
    chat_id      TEXT PRIMARY KEY,
    username     TEXT NOT NULL DEFAULT '',
    first_name   TEXT NOT NULL DEFAULT '',
    requested_ts INTEGER NOT NULL DEFAULT 0,
    status       TEXT NOT NULL DEFAULT 'pending'
);

CREATE TABLE IF NOT EXISTS ignored (
    node_id    TEXT NOT NULL,
    service_id TEXT NOT NULL,
    PRIMARY KEY (node_id, service_id)
);

-- Containers are not services: they are not in the config, they come and go with whatever the
-- operator runs, and their alerting rule is different (one message per stop, never a 6-hour repeat).
-- This table is what makes "already alerted", "stopped deliberately" and "may exit" survive a
-- restart; an in-memory flag would resurrect an alert for something that was silenced on purpose.
CREATE TABLE IF NOT EXISTS portainer_container (
    node_id     TEXT NOT NULL,
    name        TEXT NOT NULL,
    last_state  TEXT NOT NULL DEFAULT 'unknown',
    alerted_at  INTEGER NOT NULL DEFAULT 0,
    intentional INTEGER NOT NULL DEFAULT 0,
    pinned      INTEGER NOT NULL DEFAULT 0,
    may_exit    INTEGER NOT NULL DEFAULT 0,
    last_error  TEXT NOT NULL DEFAULT '',
    -- What the operator calls it. Docker names are immutable and often ugly (`ghcr.io/...`), so the
    -- dashboard shows this when it is set and the real name otherwise. Never sent back to Docker.
    label       TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (node_id, name)
);

-- v3: a tail registers itself, so the head can name it, know how often it reports, and decide
-- when its silence means trouble. Without this there is nowhere to keep a node's interval.
CREATE TABLE IF NOT EXISTS push_subscriptions (
    endpoint_hash TEXT PRIMARY KEY,
    endpoint      TEXT NOT NULL,
    p256dh        TEXT NOT NULL,
    auth          TEXT NOT NULL,
    node_id       TEXT NOT NULL DEFAULT '',
    user_agent    TEXT NOT NULL DEFAULT '',
    created_ts    INTEGER NOT NULL DEFAULT 0,
    last_delivered_ts INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS nodes (
    node_id       TEXT    PRIMARY KEY,  -- every node this process has heard from
    name          TEXT    NOT NULL DEFAULT '',
    interval_s    INTEGER NOT NULL DEFAULT 30,
    token_sha256  TEXT    NOT NULL DEFAULT '',
    first_seen_ts INTEGER NOT NULL DEFAULT 0,
    last_seen_ts  INTEGER NOT NULL DEFAULT 0,
    reported_name TEXT    NOT NULL DEFAULT '',
    display_name  TEXT    NOT NULL DEFAULT '',
    -- The device card the node last reported: cpu, memory, disk, uptime, thermal. Stored as
    -- JSON because the shape belongs to the probe side and the head only renders it.
    metrics_json  TEXT    NOT NULL DEFAULT ''
);
"#;

/// Forget every node except this machine.
///
/// Forget every other machine completely, enrolment included.
///
/// A node only aggregates others while it acts as head. Once it stops, everything it knew about
/// them is dead weight: the phone's node picker would still offer machines this box no longer
/// tracks, and their services would sit in the dashboard as permanently unavailable. Called
/// automatically when the role switches away from head, so nothing is ever cleared by hand.
///
/// The enrolment goes too, deliberately. A machine that later wants back in must `enrol` again,
/// which is the point: dropping the roster is a real unpairing, not a pause. Keeping token digests
/// for machines this node no longer watches would leave standing credentials for absent hosts.
pub fn forget_other_nodes(db_path: &Path, keep_node_id: &str) -> Result<usize, String> {
    let conn = connect(db_path).map_err(|e| e.to_string())?;
    let mut removed = 0;
    for sql in [
        "DELETE FROM service_state WHERE node_id <> ?1",
        "DELETE FROM service_checks WHERE node_id <> ?1",
        "DELETE FROM hourly_rollup WHERE node_id <> ?1",
        "DELETE FROM incidents WHERE node_id <> ?1",
        "DELETE FROM ignored WHERE node_id <> ?1",
        "DELETE FROM nodes WHERE node_id <> ?1",
    ] {
        if let Ok(mut stmt) = conn.prepare(sql) {
            if let Ok(n) = stmt.execute([keep_node_id]) {
                removed += n;
            }
        }
    }
    Ok(removed)
}

/// The name a person recognises for a node: the display name if the operator set one, else the
/// hostname the machine reported, else the id. An alert that says `watchdog` reads as a typo.
/// A consistent copy of the database, without stopping the process.
///
/// `VACUUM INTO` is the only way to snapshot a database that is being written to: a plain `cp` can
/// catch a half-applied transaction and a WAL that has not been checkpointed.
pub fn vacuum_into(src: &Path, dest: &Path) -> Result<(), String> {
    let conn = connect(src).map_err(|e| e.to_string())?;
    conn.execute("VACUUM INTO ?1", [dest.to_string_lossy().to_string()])
        .map_err(|e| format!("VACUUM INTO {}: {e}", dest.display()))?;
    Ok(())
}

/// The schema version recorded inside a database file, without migrating it.
pub fn version_of(path: &Path) -> Result<i64, String> {
    let conn = connect(path).map_err(|e| e.to_string())?;
    conn.query_row("SELECT version FROM schema_version LIMIT 1", [], |r| r.get(0))
        .map_err(|e| format!("cannot read the schema version of {}: {e}", path.display()))
}

/// A stored push subscription.
#[derive(Debug, Clone)]
pub struct PushSub {
    pub endpoint_hash: String,
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    pub node_id: String,
    pub user_agent: String,
    pub created_ts: i64,
    pub last_delivered_ts: i64,
}

/// The digest that identifies a subscription row.
///
/// The endpoint is a capability URL; hashing it keeps a credential out of an indexed column and out
/// of anything that prints a primary key.
pub fn endpoint_hash(endpoint: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(endpoint.as_bytes());
    let out = h.finalize();
    let mut s = String::with_capacity(out.len() * 2);
    for b in out.iter() {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Store or refresh a subscription. Re-subscribing the same device is an update, not a duplicate.
pub fn push_upsert(path: &Path, sub: &PushSub) -> rusqlite::Result<()> {
    let conn = connect(path)?;
    conn.execute(
        "INSERT INTO push_subscriptions \
         (endpoint_hash, endpoint, p256dh, auth, node_id, user_agent, created_ts, last_delivered_ts) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
         ON CONFLICT(endpoint_hash) DO UPDATE SET \
            endpoint = excluded.endpoint, \
            p256dh   = excluded.p256dh, \
            auth     = excluded.auth, \
            node_id  = excluded.node_id, \
            user_agent = excluded.user_agent",
        rusqlite::params![
            sub.endpoint_hash,
            sub.endpoint,
            sub.p256dh,
            sub.auth,
            sub.node_id,
            sub.user_agent,
            sub.created_ts,
            sub.last_delivered_ts,
        ],
    )?;
    Ok(())
}

/// Every subscription, oldest first, so the list in the UI is stable.
pub fn push_list(path: &Path) -> rusqlite::Result<Vec<PushSub>> {
    let conn = connect(path)?;
    let mut stmt = conn.prepare(
        "SELECT endpoint_hash, endpoint, p256dh, auth, node_id, user_agent, created_ts, last_delivered_ts \
         FROM push_subscriptions ORDER BY created_ts ASC, endpoint_hash ASC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(PushSub {
            endpoint_hash: r.get(0)?,
            endpoint: r.get(1)?,
            p256dh: r.get(2)?,
            auth: r.get(3)?,
            node_id: r.get(4)?,
            user_agent: r.get(5)?,
            created_ts: r.get(6)?,
            last_delivered_ts: r.get(7)?,
        })
    })?;
    rows.collect()
}

/// Delete by digest. Called when a push service answers `410` or `404`: the endpoint is dead by
/// definition and retrying it burns the service's patience for nothing.
pub fn push_delete(path: &Path, endpoint_hash: &str) -> rusqlite::Result<bool> {
    let conn = connect(path)?;
    let n = conn.execute(
        "DELETE FROM push_subscriptions WHERE endpoint_hash = ?1",
        [endpoint_hash],
    )?;
    Ok(n > 0)
}

/// Record that a subscription accepted a push, so the UI can show a device is still live.
pub fn push_mark_delivered(path: &Path, endpoint_hash: &str, ts: i64) -> rusqlite::Result<()> {
    let conn = connect(path)?;
    conn.execute(
        "UPDATE push_subscriptions SET last_delivered_ts = ?2 WHERE endpoint_hash = ?1",
        rusqlite::params![endpoint_hash, ts],
    )?;
    Ok(())
}

pub fn node_label(db_path: &Path, node_id: &str) -> Option<String> {
    // The name the operator set in Settings lives in `settings`, and the row for this machine is
    // synthesised rather than stored, so `nodes.display_name` is empty for it. Reading only that
    // column printed the raw hostname (`some-machine.local`) in every silence alert.
    let chosen = display_name(db_path, node_id);
    if !chosen.trim().is_empty() {
        return Some(chosen);
    }
    let conn = connect(db_path).ok()?;
    let mut stmt = conn
        .prepare("SELECT display_name, reported_name, name FROM nodes WHERE node_id = ?1")
        .ok()?;
    let row = stmt
        .query_row([node_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .ok()?;
    for candidate in [row.0, row.1, row.2] {
        if !candidate.trim().is_empty() {
            return Some(candidate);
        }
    }
    None
}

// `libc::time_t` is deprecated on musl because it became 64-bit in musl 1.2.0. The alias still
// resolves to the platform's own type, which is what `localtime_r` declares, so using it is correct
// — but only if that type can hold the i64 we hand it. Assert it rather than assume: a 32-bit
// `time_t` would truncate silently and stamp an alert with a wrong hour.
#[allow(deprecated)]
const _: () = assert!(
    std::mem::size_of::<libc::time_t>() == std::mem::size_of::<i64>(),
    "localtime_r needs a 64-bit time_t; an alert would otherwise print a truncated hour"
);

/// Hours and minutes in local time, for a human-readable stamp in an alert.
///
/// Split by platform rather than checked at runtime: Windows has no `localtime_r`, and it names its
/// equivalent `localtime_s` with the arguments the other way round and an errno return.
pub fn local_hm(ts: i64) -> (u32, u32) {
    #[allow(deprecated)]
    unsafe {
        let t = ts as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        #[cfg(windows)]
        {
            if libc::localtime_s(&mut tm, &t) != 0 {
                return (0, 0);
            }
        }
        #[cfg(not(windows))]
        {
            if libc::localtime_r(&t, &mut tm).is_null() {
                return (0, 0);
            }
        }
        (tm.tm_hour as u32, tm.tm_min as u32)
    }
}

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// One short-lived connection per transaction, matching the Python `connect()` contract.
pub fn connect(path: &Path) -> rusqlite::Result<Connection> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_URI,
    )?;
    conn.busy_timeout(std::time::Duration::from_millis(5000))?;
    let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
    Ok(conn)
}

/// Create or upgrade the schema, returning the version now on disk.
pub fn init(path: &Path) -> rusqlite::Result<i64> {
    let conn = connect(path)?;
    conn.execute_batch(SCHEMA)?;
    // Additive columns for databases created before them. SQLite has no `ADD COLUMN IF NOT EXISTS`,
    // so the duplicate-column error is the expected answer on every start after the first.
    let _ = conn.execute(
        "ALTER TABLE portainer_container ADD COLUMN label TEXT NOT NULL DEFAULT ''",
        [],
    );
    let current: Option<i64> = conn
        .query_row("SELECT version FROM schema_version LIMIT 1", [], |r| r.get(0))
        .ok();
    match current {
        None => {
            conn.execute(
                "INSERT INTO schema_version (version, applied_ts) VALUES (?, ?)",
                (SCHEMA_VERSION, now()),
            )?;
            conn.execute(
                "CREATE UNIQUE INDEX IF NOT EXISTS ux_checks ON service_checks (node_id, service_id, observed_at)",
                [],
            )?;
            // One token, one machine. Empty means "not enrolled yet" and is exempt, so several
            // nodes can wait for a token without colliding.
            conn.execute(
                "CREATE UNIQUE INDEX IF NOT EXISTS ux_nodes_token ON nodes (token_sha256) \
                 WHERE token_sha256 <> ''",
                [],
            )?;
            Ok(SCHEMA_VERSION)
        }
        Some(v) if v < SCHEMA_VERSION => {
            let mut version = v;
            if version < 2 {
                // v2 dropped `intentional` in favour of `ignored`. Carry the operator's intent
                // across rather than silently un-ignoring services they marked as meant-to-be-off.
                let has: bool = conn
                    .query_row(
                        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='intentional'",
                        [],
                        |_| Ok(true),
                    )
                    .unwrap_or(false);
                if has {
                    conn.execute(
                        "INSERT OR IGNORE INTO ignored (node_id, service_id) SELECT node_id, service_id FROM intentional",
                        [],
                    )?;
                    conn.execute("DROP TABLE intentional", [])?;
                }
                version = 2;
            }
            if version < 3 {
                // Add observed_at if the table predates it. Existing rows keep 0, which would
                // collide under the new unique index, so they are backfilled from timestamp:
                // for a local head the two are the same observation anyway.
                let has_col: bool = conn
                    .query_row(
                        "SELECT 1 FROM pragma_table_info('service_checks') WHERE name='observed_at'",
                        [],
                        |_| Ok(true),
                    )
                    .unwrap_or(false);
                if !has_col {
                    conn.execute(
                        "ALTER TABLE service_checks ADD COLUMN observed_at INTEGER NOT NULL DEFAULT 0",
                        [],
                    )?;
                }
                conn.execute(
                    "UPDATE service_checks SET observed_at = timestamp WHERE observed_at = 0",
                    [],
                )?;
                // v3 makes a check idempotent: the unique index below turns a retried report into
                // a no-op. Existing databases carry duplicate rows from the old unconstrained
                // INSERT (two writers, one second), so they are collapsed first or the index
                // cannot be built.
                conn.execute(
                    "DELETE FROM service_checks WHERE rowid NOT IN (\
                     SELECT MIN(rowid) FROM service_checks GROUP BY node_id, service_id, timestamp)",
                    [],
                )?;
                version = 3;
            }
            if version < 4 {
                // Two new columns: the name the device reports about itself, and an optional
                // name the operator prefers. Keeping them apart means clearing an override
                // restores what the machine actually calls itself.
                for (col, ddl) in [
                    ("reported_name", "ALTER TABLE nodes ADD COLUMN reported_name TEXT NOT NULL DEFAULT ''"),
                    ("display_name", "ALTER TABLE nodes ADD COLUMN display_name TEXT NOT NULL DEFAULT ''"),
                ] {
                    let has: bool = conn
                        .query_row(
                            "SELECT 1 FROM pragma_table_info('nodes') WHERE name = ?",
                            (col,),
                            |_| Ok(true),
                        )
                        .unwrap_or(false);
                    if !has {
                        conn.execute(ddl, [])?;
                    }
                }
                conn.execute("UPDATE nodes SET reported_name = name WHERE reported_name = ''", [])?;
                version = 4;
            }
            if version < 5 {
                // v5 makes a token unique to one machine. The index itself is created below, after
                // this block, so the migration only has to clear any pre-existing duplicate. An
                // operator who reused a token has to re-enrol one node; there is no safe guess.
                conn.execute(
                    "UPDATE nodes SET token_sha256 = '' WHERE token_sha256 <> '' AND rowid NOT IN (\
                     SELECT MIN(rowid) FROM nodes WHERE token_sha256 <> '' GROUP BY token_sha256)",
                    [],
                )?;
                version = 5;
            }
            if version < 6 {
                let has: bool = conn
                    .query_row(
                        "SELECT 1 FROM pragma_table_info('nodes') WHERE name='metrics_json'",
                        [],
                        |_| Ok(true),
                    )
                    .unwrap_or(false);
                if !has {
                    conn.execute(
                        "ALTER TABLE nodes ADD COLUMN metrics_json TEXT NOT NULL DEFAULT ''",
                        [],
                    )?;
                }
                version = 6;
            }
            if version < 7 {
                // Where a service listens is a fact the tail knows and the head does not, so it
                // has to be stored rather than recomputed.
                for col in ["ports", "addr"] {
                    let has: bool = conn
                        .query_row(
                            &format!("SELECT 1 FROM pragma_table_info('service_state') WHERE name='{col}'"),
                            [],
                            |_| Ok(true),
                        )
                        .unwrap_or(false);
                    if !has {
                        conn.execute(
                            &format!("ALTER TABLE service_state ADD COLUMN {col} TEXT NOT NULL DEFAULT ''"),
                            [],
                        )?;
                    }
                }
                version = 7;
            }
            if version < 8 {
                // Memory per service. Added after the fact, so an existing database gains the
                // column here rather than being rebuilt — the history in it is the point.
                let has: bool = conn
                    .query_row(
                        "SELECT 1 FROM pragma_table_info('service_state') WHERE name='ram_mb'",
                        [],
                        |_| Ok(true),
                    )
                    .unwrap_or(false);
                if !has {
                    conn.execute(
                        "ALTER TABLE service_state ADD COLUMN ram_mb REAL NOT NULL DEFAULT 0",
                        [],
                    )?;
                }
                version = 8;
            }
            if version < 9 {
                // Pairing handshake. A tail asks to join; the head shows the request with approve
                // and reject, because a token arriving over the network is not the same as an
                // operator deciding to trust that machine. The token digest is stored here on
                // approval — during the request itself it is not yet a credential.
                conn.execute(
                    "CREATE TABLE IF NOT EXISTS pair_requests (
                        id            INTEGER PRIMARY KEY AUTOINCREMENT,
                        node_id       TEXT    NOT NULL,
                        name          TEXT    NOT NULL DEFAULT '',
                        token_sha256  TEXT    NOT NULL DEFAULT '',
                        address       TEXT    NOT NULL DEFAULT '',
                        interval_s    INTEGER NOT NULL DEFAULT 30,
                        requested_ts  INTEGER NOT NULL DEFAULT 0,
                        status        TEXT    NOT NULL DEFAULT 'pending'
                     )",
                    [],
                )?;
                conn.execute(
                    "CREATE UNIQUE INDEX IF NOT EXISTS ux_pair_pending ON pair_requests (node_id) \
                     WHERE status = 'pending'",
                    [],
                )?;
                version = 9;
            }
            if version < 10 {
                // Operator credentials, deliberately not in config.toml: a hash in a config file
                // gets copied into dotfiles repositories and pasted into issue reports. The session
                // secret lives here too, so a restart does not log every device out.
                conn.execute(
                    "CREATE TABLE IF NOT EXISTS settings (
                        key   TEXT PRIMARY KEY,
                        value TEXT NOT NULL DEFAULT ''
                     )",
                    [],
                )?;
                version = 10;
            }
            if version < 11 {
                // Telegram chat approvals, mirroring machine pairing: a chat that messages the bot
                // is a request, not a credential, until the operator ticks it.
                conn.execute(
                    "CREATE TABLE IF NOT EXISTS telegram_chats (
                        chat_id      TEXT PRIMARY KEY,
                        username     TEXT NOT NULL DEFAULT '',
                        first_name   TEXT NOT NULL DEFAULT '',
                        requested_ts INTEGER NOT NULL DEFAULT 0,
                        status       TEXT NOT NULL DEFAULT 'pending'
                     )",
                    [],
                )?;
                version = 11;
            }
            if version < 12 {
                // Web push subscriptions. One row per device, not per session: a subscription is a
                // device's standing permission to be told about this install.
                //
                // Keyed by the endpoint's SHA-256 rather than the endpoint itself. An endpoint is a
                // capability URL — whoever holds it can send to that phone — so it does not belong
                // in an indexed column or in any log line. The full URL is kept because the send
                // path needs it; the digest is what identifies the row.
                //
                // node_id is provenance, not a foreign key: nothing cascades. Removing a machine
                // must not silently unsubscribe a phone.
                conn.execute(
                    "CREATE TABLE IF NOT EXISTS push_subscriptions (
                        endpoint_hash TEXT PRIMARY KEY,
                        endpoint      TEXT NOT NULL,
                        p256dh        TEXT NOT NULL,
                        auth          TEXT NOT NULL,
                        node_id       TEXT NOT NULL DEFAULT '',
                        user_agent    TEXT NOT NULL DEFAULT '',
                        created_ts    INTEGER NOT NULL DEFAULT 0,
                        last_delivered_ts INTEGER NOT NULL DEFAULT 0
                     )",
                    [],
                )?;
                version = 12;
            }
            if version < 13 {
                conn.execute_batch(
                    "CREATE TABLE IF NOT EXISTS push_beats (
                         service_id    TEXT PRIMARY KEY,
                         last_beat_ts  INTEGER NOT NULL DEFAULT 0,
                         beats         INTEGER NOT NULL DEFAULT 0
                     );",
                )?;
                version = 13;
            }
            conn.execute(
                "UPDATE schema_version SET version = ?, applied_ts = ?",
                (version, now()),
            )?;
            conn.execute(
                "CREATE UNIQUE INDEX IF NOT EXISTS ux_checks ON service_checks (node_id, service_id, observed_at)",
                [],
            )?;
            // One token, one machine. Empty means "not enrolled yet" and is exempt, so several
            // nodes can wait for a token without colliding.
            conn.execute(
                "CREATE UNIQUE INDEX IF NOT EXISTS ux_nodes_token ON nodes (token_sha256) \
                 WHERE token_sha256 <> ''",
                [],
            )?;
            Ok(version)
        }
        Some(v) => Ok(v),
    }
}

pub fn version(path: &Path) -> rusqlite::Result<i64> {
    let conn = connect(path)?;
    let v: Option<i64> = conn
        .query_row("SELECT version FROM schema_version LIMIT 1", [], |r| r.get(0))
        .ok();
    Ok(v.unwrap_or(0))
}

/// Drop expired raw checks and rollups; returns (checks_deleted, rollups_deleted).
pub fn prune(path: &Path, at: Option<i64>) -> rusqlite::Result<(usize, usize)> {
    let at = at.unwrap_or_else(now);
    let conn = connect(path)?;
    let checks = conn.execute("DELETE FROM service_checks WHERE timestamp < ?", (at - RAW_RETENTION_S,))?;
    let rollups = conn.execute("DELETE FROM hourly_rollup WHERE hour_ts < ?", (at - ROLLUP_RETENTION_S,))?;
    Ok((checks, rollups))
}

/// Read the ignored set at serve time — never baked into a snapshot (invariant I6).
pub fn ignored_ids(path: &Path, node_id: &str) -> rusqlite::Result<Vec<String>> {
    let conn = connect(path)?;
    let mut stmt =
        conn.prepare("SELECT service_id FROM ignored WHERE node_id = ? ORDER BY service_id")?;
    let rows = stmt.query_map((node_id,), |r| r.get::<_, String>(0))?;
    rows.collect()
}

/// A cached certificate expiry, so the handshake happens once a day and not once a poll.
///
/// Value is `days_left|checked_at`, one row per service. The cache is what makes this feature
/// affordable: a certificate's expiry does not move between polls, so re-reading it every thirty
/// seconds would be a TLS connection spent on an unchanging fact.
pub fn set_cert_days(db_path: &Path, service_id: &str, days: i64) {
    if let Ok(conn) = connect(db_path) {
        let _ = conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            (format!("cert:{service_id}"), format!("{days}|{}", now())),
        );
    }
}

/// The cached days-left, or `None` when it has never been read or the reading is stale.
pub fn cert_days(db_path: &Path, service_id: &str, max_age_s: i64) -> Option<i64> {
    let conn = connect(db_path).ok()?;
    let v: String = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            (format!("cert:{service_id}"),),
            |r| r.get(0),
        )
        .ok()?;
    let (days, at) = v.split_once('|')?;
    if now() - at.parse::<i64>().ok()? > max_age_s {
        return None;
    }
    days.parse::<i64>().ok()
}

/// Drop a cached expiry, so an uploaded certificate is re-read on the next wave rather than a day
/// later. The operator just changed the thing the cache describes.
pub fn forget_cert_days(db_path: &Path) {
    if let Ok(conn) = connect(db_path) {
        let _ = conn.execute("DELETE FROM settings WHERE key LIKE 'cert:%'", []);
    }
}

/// Services currently recorded as down, with the detail to repeat.
pub fn down_services(db_path: &Path) -> rusqlite::Result<Vec<(String, String, String, String)>> {
    let conn = connect(db_path)?;
    let mut st = conn.prepare(
        "SELECT node_id, service_id, name, last_detail FROM service_state WHERE state = 'down' ORDER BY node_id, service_id",
    )?;
    // The node travels with the service: a repeat alert has to name the machine it is about, and
    // looking the node up by the service id is what made these read "9router is still down".
    let rows = st.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    Ok(rows.flatten().collect())
}

/// Drop rows for services that are no longer in the config.
///
/// Nothing used to delete a service row, so a service deleted while it was down stayed in the
/// database at its last state and `due_repeats` kept alerting on it every six hours, forever. Only
/// services belonging to `node_id` are considered, so a tail's rows are never judged against the
/// head's config.
pub fn prune_missing_services(db_path: &Path, node_id: &str, live: &[String]) -> usize {
    let Ok(conn) = connect(db_path) else { return 0 };
    let mut st = match conn.prepare("SELECT service_id FROM service_state WHERE node_id = ?1") {
        Ok(v) => v,
        Err(_) => return 0,
    };
    let known: Vec<String> = match st.query_map([node_id], |r| r.get::<_, String>(0)) {
        Ok(rows) => rows.flatten().collect(),
        Err(_) => return 0,
    };
    drop(st);
    let mut removed = 0;
    for id in known {
        if live.iter().any(|l| l == &id) {
            continue;
        }
        let ok = conn
            .execute(
                "DELETE FROM service_state WHERE node_id = ?1 AND service_id = ?2",
                (node_id, &id),
            )
            .unwrap_or(0);
        if ok > 0 {
            // The alert stamp goes with it, or a service re-added later would wait out a stale six
            // hour window before it could say anything.
            let _ = conn.execute(
                "DELETE FROM settings WHERE key = ?1",
                (format!("alerted:{node_id}:{id}"),),
            );
            removed += 1;
        }
    }
    removed
}

/// When this service was last named in an alert, so a long outage can repeat itself once.
///
/// Stored rather than held in memory because the common case for a six-hour repeat is a process that
/// restarted somewhere in the middle of it. An in-memory stamp would fire the moment it came back up.
/// The key names the node as well as the service. Two tails both watching `syncthing` are two
/// services with different histories, and a shared stamp let one machine's repeat silence the
/// other's for as long as it kept failing.
fn alerted_key(node_id: &str, service_id: &str) -> String {
    format!("alerted:{node_id}:{service_id}")
}

pub fn set_last_alerted(db_path: &Path, node_id: &str, service_id: &str, ts: i64) {
    if let Ok(conn) = connect(db_path) {
        let _ = conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            (alerted_key(node_id, service_id), ts.to_string()),
        );
    }
}

pub fn last_alerted(db_path: &Path, node_id: &str, service_id: &str) -> Option<i64> {
    let conn = connect(db_path).ok()?;
    let v: String = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            (alerted_key(node_id, service_id),),
            |r| r.get(0),
        )
        .ok()?;
    v.parse::<i64>().ok()
}

/// Clear the stamp when a service recovers, so the next outage alerts immediately rather than
/// waiting out the previous one's interval.
pub fn clear_last_alerted(db_path: &Path, node_id: &str, service_id: &str) {
    if let Ok(conn) = connect(db_path) {
        let _ = conn.execute(
            "DELETE FROM settings WHERE key = ?1",
            (alerted_key(node_id, service_id),),
        );
    }
}

#[cfg(test)]
mod due_tests {
    use super::is_due;

    #[test]
    fn no_interval_is_always_due_so_every_old_config_behaves_the_same() {
        assert!(is_due(0, Some(1), 1_000), "an unset interval must never delay a check");
    }

    #[test]
    fn a_service_never_probed_is_due_at_once() {
        assert!(is_due(600, None, 1_000), "the first look must not wait out a window");
    }

    #[test]
    fn inside_the_window_it_is_not_due_and_outside_it_is() {
        let last = 1_000;
        assert!(!is_due(600, Some(last), 1_100), "100s after a 600s window");
        assert!(!is_due(600, Some(last), 1_599), "one second early");
        assert!(is_due(600, Some(last), 1_600), "exactly due");
        assert!(is_due(600, Some(last), 9_999), "long overdue");
    }
}

/// When this service was last actually probed, by the node that owns it.
///
/// `service_checks` already records every check, so a per-service interval needs no new column. The
/// `observed_at` fallback covers a row written by a tail whose clock is the one that matters.
pub fn last_check_ts(db_path: &Path, node_id: &str, service_id: &str) -> Option<i64> {
    let conn = connect(db_path).ok()?;
    conn.query_row(
        "SELECT MAX(timestamp) FROM service_checks WHERE node_id = ?1 AND service_id = ?2",
        (node_id, service_id),
        |r| r.get::<_, Option<i64>>(0),
    )
    .ok()
    .flatten()
}

/// The last state recorded for a service, so a service that is not due can be shown as it was
/// instead of being invented.
pub fn last_state(db_path: &Path, node_id: &str, service_id: &str) -> Option<(String, String)> {
    let conn = connect(db_path).ok()?;
    conn.query_row(
        "SELECT state, last_detail FROM service_state WHERE node_id = ?1 AND service_id = ?2",
        (node_id, service_id),
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    )
    .ok()
}

/// Whether a service with `every_s` should be probed at `now`, given when it was last probed.
///
/// A service with no interval is always due, which keeps every existing config behaving exactly as it
/// did. A service never probed before is due immediately: the first look must not wait out a window.
pub fn is_due(every_s: u64, last: Option<i64>, now: i64) -> bool {
    if every_s == 0 {
        return true;
    }
    match last {
        None => true,
        Some(t) => now - t >= every_s as i64,
    }
}

/// Where a threshold alert has got to, so it fires once per crossing rather than every wave.
///
/// `stage` is the severity the operator has already been told about, and the value is when. A wave
/// that finds disk at 94% after a message about 94% says nothing; one that finds 98% after a message
/// about 94% says so once. Recovery deletes the row, which is what makes the next crossing alert
/// immediately instead of waiting out a window.
pub fn threshold_stage(db_path: &Path, key: &str) -> Option<i64> {
    let conn = connect(db_path).ok()?;
    let v: String = conn
        .query_row("SELECT value FROM settings WHERE key = ?1", (key,), |r| r.get(0))
        .ok()?;
    v.parse::<i64>().ok()
}

/// One container's remembered state. Deliberately not a service: containers come and go with
/// whatever the operator runs, are never in the config, and alert on a different rule.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContainerRow {
    pub last_state: String,
    pub alerted_at: i64,
    pub intentional: bool,
    pub pinned: bool,
    pub may_exit: bool,
    pub last_error: String,
    /// What the operator calls it; empty means Docker's own name.
    pub label: String,
}

/// Every container this machine has an opinion about, by name.
pub fn load_containers(db_path: &Path, node_id: &str) -> std::collections::HashMap<String, ContainerRow> {
    let mut out = std::collections::HashMap::new();
    let Ok(conn) = connect(db_path) else { return out };
    let Ok(mut stmt) = conn.prepare(
        "SELECT name, last_state, alerted_at, intentional, pinned, may_exit, last_error, label \
         FROM portainer_container WHERE node_id = ?1",
    ) else {
        return out;
    };
    let Ok(rows) = stmt.query_map((node_id,), |r| {
        Ok((
            r.get::<_, String>(0)?,
            ContainerRow {
                last_state: r.get(1)?,
                alerted_at: r.get(2)?,
                intentional: r.get::<_, i64>(3)? != 0,
                pinned: r.get::<_, i64>(4)? != 0,
                may_exit: r.get::<_, i64>(5)? != 0,
                last_error: r.get(6)?,
                label: r.get(7)?,
            },
        ))
    }) else {
        return out;
    };
    for row in rows.flatten() {
        out.insert(row.0, row.1);
    }
    out
}

/// Record what a container is doing now, creating the row the first time it is seen.
pub fn save_container(db_path: &Path, node_id: &str, name: &str, state: &str, error: &str) {
    if let Ok(conn) = connect(db_path) {
        let _ = conn.execute(
            "INSERT INTO portainer_container (node_id, name, last_state, last_error) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT(node_id, name) DO UPDATE SET \
                last_state = excluded.last_state, last_error = excluded.last_error",
            (node_id, name, state, error),
        );
    }
}

/// `alerted_at`, `intentional`, `pinned` or `may_exit` — never interpolated, always one of four.
pub fn set_container_flag(db_path: &Path, node_id: &str, name: &str, flag: &str, on: bool) {
    let column = match flag {
        "intentional" => "intentional",
        "pinned" => "pinned",
        "may_exit" => "may_exit",
        "alerted_at" => "alerted_at",
        _ => return,
    };
    if let Ok(conn) = connect(db_path) {
        let _ = conn.execute(
            &format!(
                "INSERT INTO portainer_container (node_id, name) VALUES (?1, ?2) \
                 ON CONFLICT(node_id, name) DO UPDATE SET {column} = ?3"
            ),
            (node_id, name, i64::from(on)),
        );
    }
}

/// What the operator calls a container. Empty clears it back to Docker's own name.
pub fn set_container_label(db_path: &Path, node_id: &str, name: &str, label: &str) {
    if let Ok(conn) = connect(db_path) {
        let _ = conn.execute(
            "INSERT INTO portainer_container (node_id, name, label) VALUES (?1, ?2, ?3) \
             ON CONFLICT(node_id, name) DO UPDATE SET label = excluded.label",
            (node_id, name, label),
        );
    }
}

/// Stamp the moment of the last alert, so a second transition inside the window stays quiet.
pub fn set_container_alerted(db_path: &Path, node_id: &str, name: &str, ts: i64) {
    if let Ok(conn) = connect(db_path) {
        let _ = conn.execute(
            "INSERT INTO portainer_container (node_id, name, alerted_at) VALUES (?1, ?2, ?3) \
             ON CONFLICT(node_id, name) DO UPDATE SET alerted_at = excluded.alerted_at",
            (node_id, name, ts),
        );
    }
}

/// Drop rows for containers that no longer exist. A removed container must not keep alerting.
pub fn prune_containers(db_path: &Path, node_id: &str, live: &[String]) -> usize {
    let Ok(conn) = connect(db_path) else { return 0 };
    let known = load_containers(db_path, node_id);
    let mut removed = 0;
    for name in known.keys() {
        if !live.iter().any(|l| l == name) {
            let _ = conn.execute(
                "DELETE FROM portainer_container WHERE node_id = ?1 AND name = ?2",
                (node_id, name),
            );
            removed += 1;
        }
    }
    removed
}

pub fn set_threshold_stage(db_path: &Path, key: &str, stage: i64) {
    if let Ok(conn) = connect(db_path) {
        let _ = conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            (key, stage.to_string()),
        );
    }
}

pub fn clear_threshold_stage(db_path: &Path, key: &str) {
    if let Ok(conn) = connect(db_path) {
        let _ = conn.execute("DELETE FROM settings WHERE key = ?1", (key,));
    }
}

/// Pause a service or a whole machine until an absolute moment.
///
/// Stored as an absolute epoch, never a countdown. A countdown restarts on every reboot, and a pause
/// that never ends is an alerts-off switch nobody remembers flipping. `id` is either a service id or
/// the node id, and the two are namespaced so a service called "mac" cannot silence the machine.
/// The deadline that means "until I say otherwise".
///
/// `0` already means resume in three places, so yes/no needed its own value and a far-future
/// timestamp would render as a nonsense countdown.
pub const PAUSE_FOREVER: i64 = -1;

pub fn set_pause(db_path: &Path, id: &str, until_ts: i64) -> Result<(), String> {
    let conn = connect(db_path).map_err(|e| e.to_string())?;
    let key = format!("paused:{id}");
    if until_ts == PAUSE_FOREVER {
        return conn
            .execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                (&key, PAUSE_FOREVER.to_string()),
            )
            .map(|_| ())
            .map_err(|e| e.to_string());
    }
    if until_ts <= now() {
        conn.execute("DELETE FROM settings WHERE key = ?1", (&key,))
            .map(|_| ())
            .map_err(|e| e.to_string())
    } else {
        conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            (&key, until_ts.to_string()),
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }
}

/// Every id whose pause is still running, as of `at`.
pub fn paused_ids(db_path: &Path, at: i64) -> Vec<String> {
    let Ok(conn) = connect(db_path) else { return Vec::new() };
    let Ok(mut st) = conn.prepare("SELECT key, value FROM settings WHERE key LIKE 'paused:%'") else {
        return Vec::new();
    };
    st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map(|rows| {
            rows.flatten()
                .filter(|(_, v)| {
                    v.parse::<i64>()
                        .map(|t| t == PAUSE_FOREVER || t > at)
                        .unwrap_or(false)
                })
                .filter_map(|(k, _)| k.strip_prefix("paused:").map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

/// When a pause ends, for the card that says how long is left.
pub fn paused_until(db_path: &Path, id: &str) -> Option<i64> {
    let conn = connect(db_path).ok()?;
    let v: String = conn
        .query_row("SELECT value FROM settings WHERE key = ?1", (format!("paused:{id}"),), |r| r.get(0))
        .ok()?;
    // `None` for an indefinite pause, so the card draws no countdown rather than a date in 1970.
    v.parse::<i64>()
        .ok()
        .filter(|t| *t == PAUSE_FOREVER || *t > now())
        .filter(|t| *t != PAUSE_FOREVER)
}

/// Record a beat. Returns the new total, which the route echoes so a script can log it.
pub fn record_beat(db_path: &Path, service_id: &str) -> rusqlite::Result<i64> {
    let conn = connect(db_path)?;
    conn.execute(
        "INSERT INTO push_beats (service_id, last_beat_ts, beats) VALUES (?1, ?2, 1) \
         ON CONFLICT(service_id) DO UPDATE SET last_beat_ts = excluded.last_beat_ts, \
                                              beats = beats + 1",
        (service_id, now()),
    )?;
    Ok(conn
        .query_row("SELECT beats FROM push_beats WHERE service_id = ?1", (service_id,), |r| r.get(0))
        .unwrap_or(1))
}

/// Forget a beat row, so removing and re-adding a monitor does not inherit a stale timestamp.
pub fn forget_beat(db_path: &Path, service_id: &str) {
    if let Ok(conn) = connect(db_path) {
        let _ = conn.execute("DELETE FROM push_beats WHERE service_id = ?1", (service_id,));
    }
}

/// Per-service push secrets, hashed. One credential per monitor, so a leaked script can only beat
/// the monitor it was written for.
fn beat_key(service_id: &str) -> String {
    format!("beat_secret:{service_id}")
}

pub fn set_beat_secret(db_path: &Path, service_id: &str, digest: &str) -> Result<(), String> {
    let conn = connect(db_path).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        (beat_key(service_id), digest),
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

pub fn beat_secret(db_path: &Path, service_id: &str) -> Option<String> {
    let conn = connect(db_path).ok()?;
    conn.query_row(
        "SELECT value FROM settings WHERE key = ?1",
        (beat_key(service_id),),
        |r| r.get::<_, String>(0),
    )
    .ok()
}

/// Every service id that has a push digest, so the route can refuse an unknown one without a
/// separate index.
pub fn beat_services(db_path: &Path) -> Vec<String> {
    let Ok(conn) = connect(db_path) else { return Vec::new() };
    let Ok(mut st) = conn.prepare("SELECT key FROM settings WHERE key LIKE 'beat_secret:%'") else {
        return Vec::new();
    };
    st.query_map([], |r| r.get::<_, String>(0))
        .map(|rows| {
            rows.flatten()
                .filter_map(|k| k.strip_prefix("beat_secret:").map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

/// A display name the operator typed, for any device including this one.
///
/// The head keeps no row in `nodes` for itself — `nodes_list` synthesises it — so an `UPDATE nodes`
/// for the local machine matches zero rows and reports success while writing nothing. That is exactly
/// how the rename button came to accept an edit and forget it. Overrides therefore live in `settings`
/// under a per-node key, which works for the local machine and for remote ones alike.
fn display_key(node_id: &str) -> String {
    format!("display_name:{node_id}")
}

pub fn set_display_name(db_path: &Path, node_id: &str, name: &str) -> Result<(), String> {
    let conn = connect(db_path).map_err(|e| e.to_string())?;
    let key = display_key(node_id);
    if name.is_empty() {
        conn.execute("DELETE FROM settings WHERE key = ?1", (&key,))
            .map(|_| ())
            .map_err(|e| e.to_string())
    } else {
        conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            (&key, name),
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }
}

pub fn display_name(db_path: &Path, node_id: &str) -> String {
    let Ok(conn) = connect(db_path) else { return String::new() };
    conn.query_row(
        "SELECT value FROM settings WHERE key = ?1",
        (display_key(node_id),),
        |r| r.get::<_, String>(0),
    )
    .unwrap_or_default()
}

#[cfg(test)]
mod realert_tests {
    use super::*;

    fn temp_db(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("of-real-{}-{}.db", tag, std::process::id()));
        let _ = std::fs::remove_file(&p);
        init(&p).unwrap();
        p
    }

    #[test]
    fn the_stamp_survives_a_restart() {
        let db = temp_db("stamp");
        set_last_alerted(&db, "node-a", "svc", 1000);
        // A fresh read is what a restarted process does; an in-memory stamp would be gone here.
        assert_eq!(last_alerted(&db, "node-a", "svc"), Some(1000));
        std::fs::remove_file(&db).ok();
    }

    #[test]
    fn recovery_clears_the_stamp_so_the_next_outage_alerts_at_once() {
        let db = temp_db("clear");
        set_last_alerted(&db, "node-a", "svc", now());
        clear_last_alerted(&db, "node-a", "svc");
        assert_eq!(last_alerted(&db, "node-a", "svc"), None);
        std::fs::remove_file(&db).ok();
    }

    #[test]
    fn only_services_recorded_as_down_are_repeated() {
        let db = temp_db("down");
        let conn = connect(&db).unwrap();
        for (id, state) in [("a", "down"), ("b", "up"), ("c", "degraded")] {
            conn.execute(
                "INSERT INTO service_state (node_id, service_id, state, last_detail) VALUES ('n', ?1, ?2, 'x')",
                (id, state),
            )
            .unwrap();
        }
        let down = down_services(&db).unwrap();
        assert_eq!(down.len(), 1, "only the down one repeats: {down:?}");
        assert_eq!(down[0].0, "n", "the node travels with it: {down:?}");
        assert_eq!(down[0].1, "a");
        std::fs::remove_file(&db).ok();
    }
}

#[cfg(test)]
mod pause_tests {
    use super::*;

    fn temp_db(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("of-pause-{}-{}.db", tag, std::process::id()));
        let _ = std::fs::remove_file(&p);
        init(&p).unwrap();
        p
    }

    #[test]
    fn an_indefinite_pause_never_expires() {
        let db = temp_db("inf");
        set_pause(&db, "svc", PAUSE_FOREVER).unwrap();

        // Paused now, and still paused a year from now: the point of the option.
        assert_eq!(paused_ids(&db, now()), vec!["svc".to_string()]);
        assert_eq!(paused_ids(&db, now() + 365 * 86_400), vec!["svc".to_string()]);

        // No countdown to draw, so nothing to show: the card says "indefinitely" instead.
        assert_eq!(paused_until(&db, "svc"), None);

        // And resume still works, which is what proves -1 is not mistaken for "expired".
        set_pause(&db, "svc", 0).unwrap();
        assert!(paused_ids(&db, now()).is_empty());
        assert_eq!(paused_until(&db, "svc"), None);
        std::fs::remove_file(&db).ok();
    }

    #[test]
    fn zero_still_means_resume_and_not_forever() {
        let db = temp_db("zero");
        set_pause(&db, "svc", now() + 600).unwrap();
        assert_eq!(paused_ids(&db, now()).len(), 1);
        // 0 is the value three layers already used for "resume now"; -1 must not collide with it.
        set_pause(&db, "svc", 0).unwrap();
        assert!(paused_ids(&db, now()).is_empty(), "0 must clear the pause");
        std::fs::remove_file(&db).ok();
    }

    #[test]
    fn a_pause_is_an_absolute_moment_not_a_countdown() {
        let db = temp_db("abs");
        let until = now() + 3600;
        set_pause(&db, "svc", until).unwrap();
        // Stored as the instant itself, so a restart cannot restart the clock.
        assert_eq!(paused_until(&db, "svc"), Some(until));
        assert_eq!(paused_ids(&db, now()), vec!["svc".to_string()]);
        // Already expired reads as not paused, without being cleared first.
        assert!(paused_ids(&db, until + 1).is_empty());
        std::fs::remove_file(&db).ok();
    }

    #[test]
    fn resuming_deletes_the_row_rather_than_storing_a_past_time() {
        let db = temp_db("resume");
        set_pause(&db, "svc", now() + 600).unwrap();
        set_pause(&db, "svc", 0).unwrap();
        assert!(paused_until(&db, "svc").is_none());
        assert!(paused_ids(&db, now()).is_empty());
        std::fs::remove_file(&db).ok();
    }

    #[test]
    fn a_service_and_a_machine_can_both_be_paused_independently() {
        let db = temp_db("both");
        set_pause(&db, "mac", now() + 600).unwrap();
        set_pause(&db, "grafana", now() + 600).unwrap();
        let mut ids = paused_ids(&db, now());
        ids.sort();
        assert_eq!(ids, vec!["grafana".to_string(), "mac".to_string()]);
        std::fs::remove_file(&db).ok();
    }
}

#[cfg(test)]
mod display_name_tests {
    use super::*;

    fn temp_db(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("of-dn-{}-{}.db", name, std::process::id()));
        let _ = std::fs::remove_file(&p);
        init(&p).unwrap();
        p
    }

    /// The bug this guards: the head has no row in `nodes` for itself, so `UPDATE nodes` matched
    /// nothing and the endpoint still answered ok. A name set here has to survive a read.
    #[test]
    fn a_local_machine_can_be_renamed_without_a_nodes_row() {
        let db = temp_db("local");
        let conn = connect(&db).unwrap();
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM nodes WHERE node_id = 'self'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "precondition: the local machine has no row");

        set_display_name(&db, "self", "Workshop").unwrap();
        assert_eq!(display_name(&db, "self"), "Workshop");
        std::fs::remove_file(&db).ok();
    }

    #[test]
    fn an_empty_name_clears_the_override() {
        let db = temp_db("clear");
        set_display_name(&db, "self", "Workshop").unwrap();
        set_display_name(&db, "self", "").unwrap();
        assert_eq!(display_name(&db, "self"), "", "clearing restores the reported name");
        std::fs::remove_file(&db).ok();
    }

    #[test]
    fn two_machines_keep_their_own_names() {
        let db = temp_db("two");
        set_display_name(&db, "a", "Left").unwrap();
        set_display_name(&db, "b", "Right").unwrap();
        assert_eq!((display_name(&db, "a"), display_name(&db, "b")),
                   ("Left".to_string(), "Right".to_string()));
        std::fs::remove_file(&db).ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forgetting_other_nodes_unpairs_completely_but_keeps_this_machine() {
        let dir = std::env::temp_dir().join(format!("of-forget-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("forget.db");
        let _ = std::fs::remove_file(&db);
        init(&db).unwrap();
        let conn = connect(&db).unwrap();
        conn.execute("INSERT INTO nodes (node_id, token_sha256, last_seen_ts) VALUES ('me', 'aaa', 111)", []).unwrap();
        conn.execute("INSERT INTO nodes (node_id, token_sha256, last_seen_ts) VALUES ('other', 'bbb', 222)", []).unwrap();
        conn.execute("INSERT INTO service_state (node_id, service_id) VALUES ('other', 'ssh')", []).unwrap();
        drop(conn);

        forget_other_nodes(&db, "me").unwrap();

        let conn = connect(&db).unwrap();
        let seen: i64 = conn.query_row("SELECT last_seen_ts FROM nodes WHERE node_id='me'", [], |r| r.get(0)).unwrap();
        assert_eq!(seen, 111, "this machine's own data must survive");
        // A hard unpairing: the row goes, so its token digest goes with it and the machine must
        // enrol again. Leaving the digest behind would keep standing credentials for a host this
        // node no longer watches.
        let others: i64 = conn
            .query_row("SELECT COUNT(*) FROM nodes WHERE node_id='other'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(others, 0, "the other node must be forgotten entirely, token included");
        let states: i64 = conn
            .query_row("SELECT COUNT(*) FROM service_state WHERE node_id='other'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(states, 0, "its observations go with it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_column_survives_the_whole_ladder() {
        // The bug this exists for: the migration blocks were ordered 5, 7, 6, so a v5 database ran
        // the v7 step, recorded version 7, and then skipped the v6 step for ever — a database that
        // claimed to be current while missing a column the code writes to. Build a v5 database and
        // climb, then assert on every column the schema promises.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("v5.db");
        {
            // Build a v5 database directly: the v4 columns are there, the v6 and v7 ones are not.
            let conn = connect(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_version (version INTEGER PRIMARY KEY, applied_ts INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE nodes (
                    node_id TEXT PRIMARY KEY, name TEXT NOT NULL DEFAULT '',
                    interval_s INTEGER NOT NULL DEFAULT 30, token_sha256 TEXT NOT NULL DEFAULT '',
                    first_seen_ts INTEGER NOT NULL DEFAULT 0, last_seen_ts INTEGER NOT NULL DEFAULT 0,
                    reported_name TEXT NOT NULL DEFAULT '', display_name TEXT NOT NULL DEFAULT '');
                 CREATE TABLE service_state (
                    node_id TEXT NOT NULL, service_id TEXT NOT NULL, name TEXT NOT NULL DEFAULT '',
                    \"group\" TEXT NOT NULL DEFAULT '', status TEXT NOT NULL DEFAULT '',
                    detail TEXT NOT NULL DEFAULT '', latency_ms INTEGER NOT NULL DEFAULT 0,
                    timestamp INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (node_id, service_id));
                 CREATE TABLE service_checks (
                    node_id TEXT NOT NULL, service_id TEXT NOT NULL, status TEXT NOT NULL DEFAULT '',
                    timestamp INTEGER NOT NULL DEFAULT 0, observed_at INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE ignored (node_id TEXT NOT NULL, service_id TEXT NOT NULL,
                    PRIMARY KEY (node_id, service_id));
                 INSERT INTO schema_version (version, applied_ts) VALUES (5, 0);",
            )
            .unwrap();
        }
        let v = init(&db).unwrap();
        assert_eq!(v, SCHEMA_VERSION, "the ladder must land on the current version");
        let conn = connect(&db).unwrap();
        for (t, c) in [
            ("nodes", "reported_name"),
            ("nodes", "display_name"),
            ("nodes", "metrics_json"),
            ("service_state", "ports"),
            ("service_state", "addr"),
        ] {
            let has: bool = conn
                .query_row(
                    &format!("SELECT 1 FROM pragma_table_info('{t}') WHERE name='{c}'"),
                    [],
                    |_| Ok(true),
                )
                .unwrap_or(false);
            assert!(has, "version {v} on disk but {t}.{c} was never added");
        }
    }

    #[test]
    fn a_v11_database_gains_the_push_table() {
        // The ladder must climb, not just exist. A v11 file has no push_subscriptions; opening it
        // with this binary has to add one and land on the current version.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("v11.db");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_version (version INTEGER PRIMARY KEY, applied_ts INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO schema_version (version, applied_ts) VALUES (11, 0);
                 CREATE TABLE nodes (
                    node_id TEXT NOT NULL PRIMARY KEY, name TEXT NOT NULL DEFAULT '',
                    reported_name TEXT NOT NULL DEFAULT '', display_name TEXT NOT NULL DEFAULT '',
                    interval_s INTEGER NOT NULL DEFAULT 30, last_seen_ts INTEGER NOT NULL DEFAULT 0,
                    metrics_json TEXT NOT NULL DEFAULT '',
                    token_sha256 TEXT NOT NULL DEFAULT '');
                 CREATE TABLE service_state (
                    node_id TEXT NOT NULL, service_id TEXT NOT NULL, name TEXT NOT NULL DEFAULT '',
                    group_name TEXT NOT NULL DEFAULT '', status TEXT NOT NULL DEFAULT '',
                    detail TEXT NOT NULL DEFAULT '', latency_ms INTEGER NOT NULL DEFAULT 0,
                    timestamp INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (node_id, service_id));",
            )
            .unwrap();
        }
        let v = init(&db).unwrap();
        assert_eq!(v, SCHEMA_VERSION, "the ladder must land on the current version");

        let conn = connect(&db).unwrap();
        let has: bool = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='push_subscriptions'",
                [],
                |_| Ok(true),
            )
            .unwrap_or(false);
        assert!(has, "version {v} on disk but push_subscriptions was never created");
    }

    #[test]
    fn a_subscription_upserts_and_deletes_by_digest() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("p.db");
        init(&db).unwrap();

        let sub = PushSub {
            endpoint_hash: endpoint_hash("https://push.example/abc"),
            endpoint: "https://push.example/abc".into(),
            p256dh: "key".into(),
            auth: "sec".into(),
            node_id: "local".into(),
            user_agent: "UA/1".into(),
            created_ts: 100,
            last_delivered_ts: 0,
        };
        push_upsert(&db, &sub).unwrap();
        assert_eq!(push_list(&db).unwrap().len(), 1);

        // Re-subscribing the same endpoint updates rather than duplicating.
        let mut again = sub.clone();
        again.p256dh = "key2".into();
        push_upsert(&db, &again).unwrap();
        let all = push_list(&db).unwrap();
        assert_eq!(all.len(), 1, "one row per device, not per subscribe call");
        assert_eq!(all[0].p256dh, "key2");

        push_mark_delivered(&db, &sub.endpoint_hash, 999).unwrap();
        assert_eq!(push_list(&db).unwrap()[0].last_delivered_ts, 999);

        assert!(push_delete(&db, &sub.endpoint_hash).unwrap());
        assert!(push_list(&db).unwrap().is_empty());
        assert!(!push_delete(&db, &sub.endpoint_hash).unwrap(), "deleting twice is not an error");
    }

    #[test]
    fn the_endpoint_digest_is_stable_and_not_the_endpoint() {
        let a = endpoint_hash("https://push.example/abc");
        assert_eq!(a, endpoint_hash("https://push.example/abc"));
        assert_ne!(a, endpoint_hash("https://push.example/abd"));
        assert_eq!(a.len(), 64, "sha256 as hex");
        assert!(!a.contains("push.example"), "the capability URL must not survive in the key");
    }

    #[test]
    fn the_migration_ladder_ascends() {
        // A ladder that visits versions out of order silently skips steps; assert the source does.
        let src = include_str!("db.rs");
        let mut seen: Vec<i64> = Vec::new();
        for part in src.split("if version < ").skip(1) {
            if let Some(n) = part.split(|c: char| !c.is_ascii_digit()).next() {
                if let Ok(v) = n.parse::<i64>() {
                    if !seen.contains(&v) {
                        seen.push(v);
                    }
                }
            }
        }
        let mut ascending = seen.clone();
        ascending.sort_unstable();
        assert_eq!(seen, ascending, "migration steps are out of order: {seen:?}");
    }

    #[test]
    fn init_is_idempotent_and_reports_the_current_version() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("status.db");
        assert_eq!(init(&db).unwrap(), SCHEMA_VERSION);
        assert_eq!(init(&db).unwrap(), SCHEMA_VERSION);
        assert_eq!(version(&db).unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn v1_intentional_rows_move_into_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("old.db");
        {
            let conn = connect(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_version (version INTEGER NOT NULL, applied_ts INTEGER NOT NULL);
                 INSERT INTO schema_version VALUES (1, 0);
                 CREATE TABLE intentional (node_id TEXT NOT NULL, service_id TEXT NOT NULL,
                                           PRIMARY KEY (node_id, service_id));
                 INSERT INTO intentional VALUES ('local','docker'),('local','lmstudio');",
            )
            .unwrap();
        }
        assert_eq!(init(&db).unwrap(), SCHEMA_VERSION);
        let ignored = ignored_ids(&db, "local").unwrap();
        assert_eq!(ignored, vec!["docker".to_string(), "lmstudio".to_string()]);
        let conn = connect(&db).unwrap();
        let still: bool = conn
            .query_row("SELECT 1 FROM sqlite_master WHERE name='intentional'", [], |_| Ok(true))
            .unwrap_or(false);
        assert!(!still, "intentional table survived the migration");
    }

    #[test]
    fn two_nodes_cannot_share_a_token() {
        // One token, one machine: revoking a laptop must revoke exactly one thing.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("tok.db");
        init(&db).unwrap();
        let conn = connect(&db).unwrap();
        conn.execute(
            "INSERT INTO nodes (node_id, token_sha256) VALUES ('a', 'deadbeef')",
            [],
        )
        .unwrap();
        let clash = conn.execute(
            "INSERT INTO nodes (node_id, token_sha256) VALUES ('b', 'deadbeef')",
            [],
        );
        assert!(clash.is_err(), "the same token must not serve two nodes");
    }

    #[test]
    fn nodes_without_a_token_yet_do_not_collide() {
        // An enrolled-later node has an empty token; several must be able to wait.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("empty.db");
        init(&db).unwrap();
        let conn = connect(&db).unwrap();
        conn.execute("INSERT INTO nodes (node_id) VALUES ('a')", []).unwrap();
        conn.execute("INSERT INTO nodes (node_id) VALUES ('b')", []).unwrap();
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
    }

    #[test]
    fn ignored_ids_are_ordered_and_node_scoped() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("status.db");
        init(&db).unwrap();
        let conn = connect(&db).unwrap();
        conn.execute("INSERT INTO ignored VALUES ('local','zebra')", []).unwrap();
        conn.execute("INSERT INTO ignored VALUES ('local','alpha')", []).unwrap();
        conn.execute("INSERT INTO ignored VALUES ('remote','beta')", []).unwrap();
        assert_eq!(ignored_ids(&db, "local").unwrap(), vec!["alpha".to_string(), "zebra".to_string()]);
        assert_eq!(ignored_ids(&db, "remote").unwrap(), vec!["beta".to_string()]);
    }

    #[test]
    fn v2_database_upgrades_to_v3_and_keeps_its_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("v2.db");
        // Build a v2 database the way the old code left it: no nodes table, no unique index.
        {
            let conn = connect(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_version (version INTEGER NOT NULL, applied_ts INTEGER NOT NULL);
                 INSERT INTO schema_version VALUES (2, 0);
                 CREATE TABLE service_checks (node_id TEXT NOT NULL, service_id TEXT NOT NULL,
                    timestamp INTEGER NOT NULL, status TEXT NOT NULL, detail TEXT NOT NULL,
                    latency_ms INTEGER NOT NULL);
                 CREATE TABLE incidents (id INTEGER PRIMARY KEY AUTOINCREMENT, node_id TEXT NOT NULL,
                    service_id TEXT NOT NULL, name TEXT NOT NULL, grp TEXT NOT NULL,
                    started_ts INTEGER NOT NULL, ended_ts INTEGER, last_detail TEXT NOT NULL DEFAULT '');
                 INSERT INTO service_checks VALUES ('local','a',100,'up','HTTP 200',5);
                 INSERT INTO service_checks VALUES ('local','a',200,'down','refused',3);
                 INSERT INTO incidents (node_id,service_id,name,grp,started_ts) VALUES ('local','a','A','G',150);",
            )
            .unwrap();
        }
        assert_eq!(init(&db).unwrap(), SCHEMA_VERSION);
        let conn = connect(&db).unwrap();
        let checks: i64 = conn.query_row("SELECT COUNT(*) FROM service_checks", [], |r| r.get(0)).unwrap();
        let incs: i64 = conn.query_row("SELECT COUNT(*) FROM incidents", [], |r| r.get(0)).unwrap();
        assert_eq!(checks, 2, "migration lost check rows");
        assert_eq!(incs, 1, "migration lost incidents");
        let nodes: bool = conn
            .query_row("SELECT 1 FROM sqlite_master WHERE type='table' AND name='nodes'", [], |_| Ok(true))
            .unwrap_or(false);
        assert!(nodes, "the upgrade must create the nodes table");
        // v4 adds the two name columns; a v2 database must gain them too.
        let has_reported: bool = conn
            .query_row("SELECT 1 FROM pragma_table_info('nodes') WHERE name='reported_name'", [], |_| Ok(true))
            .unwrap_or(false);
        assert!(has_reported, "the upgrade must add reported_name");
    }

    #[test]
    fn v2_duplicate_checks_are_collapsed_before_the_index_is_built() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("dupes.db");
        {
            let conn = connect(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_version (version INTEGER NOT NULL, applied_ts INTEGER NOT NULL);
                 INSERT INTO schema_version VALUES (2, 0);
                 CREATE TABLE service_checks (node_id TEXT NOT NULL, service_id TEXT NOT NULL,
                    timestamp INTEGER NOT NULL, status TEXT NOT NULL, detail TEXT NOT NULL,
                    latency_ms INTEGER NOT NULL);
                 INSERT INTO service_checks VALUES ('local','a',100,'up','x',1);
                 INSERT INTO service_checks VALUES ('local','a',100,'up','x',1);
                 INSERT INTO service_checks VALUES ('local','a',100,'up','x',1);",
            )
            .unwrap();
        }
        // This is the real bug: two writers landed in the same second, and the old schema had no
        // constraint to stop them. The upgrade must not fail.
        assert_eq!(init(&db).unwrap(), SCHEMA_VERSION);
        let conn = connect(&db).unwrap();
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM service_checks", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "duplicates survived the migration");
    }

    #[test]
    fn a_duplicate_check_write_is_a_noop_at_v3() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("idem.db");
        init(&db).unwrap();
        let conn = connect(&db).unwrap();
        // Column order is (node_id, service_id, timestamp, status, detail, latency_ms, observed_at).
        let sql = "INSERT OR IGNORE INTO service_checks VALUES ('local','a',100,'up','x',1,100)";
        conn.execute(sql, []).unwrap();
        conn.execute(sql, []).unwrap();
        conn.execute(sql, []).unwrap();
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM service_checks", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "a retried report must not add rows");
    }

    #[test]
    fn prune_drops_only_expired_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("status.db");
        init(&db).unwrap();
        let t = 1_800_000_000i64;
        {
            let conn = connect(&db).unwrap();
            conn.execute(
                "INSERT INTO service_checks (node_id, service_id, timestamp, status, detail, latency_ms, observed_at) \
                 VALUES ('local','a',?, 'up','',0,?)",
                (t - RAW_RETENTION_S - 10, t - RAW_RETENTION_S - 10),
            )
            .unwrap();
            conn.execute(
                "INSERT INTO service_checks (node_id, service_id, timestamp, status, detail, latency_ms, observed_at) \
                 VALUES ('local','a',?, 'up','',0,?)",
                (t, t),
            )
            .unwrap();
        }
        let (checks, _) = prune(&db, Some(t)).unwrap();
        assert_eq!(checks, 1);
        let conn = connect(&db).unwrap();
        let left: i64 = conn.query_row("SELECT COUNT(*) FROM service_checks", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 1);
    }

    /// The case that cost real disk: rows from a machine that will never report again.
    ///
    /// A node removed from the roster leaves its checks behind, and nothing expired them because
    /// `prune` was never called by the runtime. On the live head that reached 78,892 rows — 85% of
    /// the table — for a node that had been gone for days. Retention has to reclaim those without
    /// help, which is what this asserts.
    #[test]
    fn prune_reclaims_a_departed_nodes_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("status.db");
        init(&db).unwrap();
        let t = 1_800_000_000i64;
        // A node that reported long ago, and a live one that reported just now.
        for (node, ts) in [("gone", t - RAW_RETENTION_S - 3_600), ("live", t)] {
            let conn = connect(&db).unwrap();
            conn.execute(
                "INSERT INTO service_checks (node_id, service_id, timestamp, status, detail, latency_ms, observed_at) \
                 VALUES (?1,'a',?2,'up','',0,?2)",
                (node, ts),
            )
            .unwrap();
        }
        let (checks, _) = prune(&db, Some(t)).unwrap();
        assert_eq!(checks, 1, "exactly the departed node's row should expire");
        let conn = connect(&db).unwrap();
        let gone: i64 = conn
            .query_row("SELECT COUNT(*) FROM service_checks WHERE node_id='gone'", [], |r| r.get(0))
            .unwrap();
        let live: i64 = conn
            .query_row("SELECT COUNT(*) FROM service_checks WHERE node_id='live'", [], |r| r.get(0))
            .unwrap();
        assert_eq!((gone, live), (0, 1), "a departed node is reclaimed, a live one is kept");
    }
}
