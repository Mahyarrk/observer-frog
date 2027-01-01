//! Configuration: TOML on disk, validated into plain structs, reloaded on mtime.
//!
//! Mirrors statushub/config.py. A broken edit never takes the poller down: the last good
//! config is kept and the error is surfaced.

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

pub const PROBES: &[&str] = &["http", "tcp", "process", "file_age", "file_json", "push", "portainer"];
pub const SINK_TYPES: &[&str] = &["ntfy", "webhook", "telegram"];

/// The poll interval is bounded because the dead man's switch uses a fixed 300 s threshold. A 10
/// minute interval would mean the switch fires during normal operation, and a 5 second one would
/// multiply the probe load for no benefit. Outside this range is refused with a reason, never
/// clamped: a clamp hides a disagreement between the file and the behaviour.
pub const MIN_POLL_INTERVAL_S: u64 = 15;
pub const MAX_POLL_INTERVAL_S: u64 = 60;

/// The interval, or a sentence saying why it was refused.
/// Which status codes count as "answering".
///
/// Three spellings, because the config file is hand-edited and each one has an obvious reader:
///
/// ```toml
/// expect_status = 200            # this code only
/// expect_status = [200, 301]     # these codes
/// expect_status = ["200-299"]    # a range, the common case
/// ```
///
/// Empty (or absent) means any answering code, which is what the catalog relies on and what every
/// install had before this version. A range whose ends are backwards is swapped rather than refused:
/// `[299-200]` is a typo with one obvious meaning, and failing the whole config over it would take
/// the poller down for something the operator can see on the card.
fn parse_status_list(v: Option<&toml::Value>) -> Vec<u16> {
    fn one(item: &str) -> Vec<u16> {
        let item = item.trim();
        if let Some((a, b)) = item.split_once('-') {
            let (Ok(a), Ok(b)) = (a.trim().parse::<u16>(), b.trim().parse::<u16>()) else {
                return Vec::new();
            };
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            return (lo..=hi).collect();
        }
        item.parse::<u16>().ok().into_iter().collect()
    }
    match v {
        Some(toml::Value::Integer(n)) => {
            let n = *n;
            if n <= 0 || n > u16::MAX as i64 { Vec::new() } else { vec![n as u16] }
        }
        Some(toml::Value::String(s)) => one(s),
        Some(toml::Value::Array(items)) => {
            let mut out = Vec::new();
            for it in items {
                match it {
                    toml::Value::Integer(n) if *n > 0 && *n <= u16::MAX as i64 => out.push(*n as u16),
                    toml::Value::String(s) => out.extend(one(s)),
                    _ => {}
                }
            }
            out.sort_unstable();
            out.dedup();
            out
        }
        _ => Vec::new(),
    }
}

pub fn check_poll_interval(n: u64) -> Result<u64, String> {
    if n < MIN_POLL_INTERVAL_S {
        return Err(format!(
            "poll_interval {n} is below the minimum of {MIN_POLL_INTERVAL_S} seconds"
        ));
    }
    if n > MAX_POLL_INTERVAL_S {
        return Err(format!(
            "poll_interval {n} is above the maximum of {MAX_POLL_INTERVAL_S} seconds"
        ));
    }
    Ok(n)
}
pub const DEFAULT_PORT: u16 = 8770;
pub const DEFAULT_POLL_INTERVAL: u64 = 30;

#[derive(Debug)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ConfigError {}

/// Seconds a probe may take when the config does not say otherwise.
///
/// Every way of building a Service must start from this value. `Service::default()` gives 0.0,
/// which the HTTP probe clamps to 0.1 s — fine for a 200-byte health endpoint and a timeout for
/// anything that redirects once (Audiobookshelf's login page, 100 KB) — and catalog instantiation
/// used to take the default.
pub const DEFAULT_PROBE_TIMEOUT: f64 = 2.0;

#[derive(Debug, Clone, Default)]
pub struct Service {
    pub id: String,
    pub probe: String,
    pub target: String,
    pub name: String,
    pub group: String,
    pub category: String,
    /// Which status codes count as "answering". Empty means any code that answered at all, which is
    /// the historical behaviour and what every catalog entry still uses: those prove identity by
    /// signature, so the code adds nothing. A custom check with no signature gets `200-299`
    /// instead, because there the code is the only evidence there is.
    pub expect_status: Vec<u16>,
    pub contains: String,
    pub field: String,
    pub max_age_s: i64,
    pub timeout: f64,
    pub ports: String,
    /// A network interface that also proves this service is up.
    ///
    /// WireGuard is the case this exists for, and it is genuinely two implementations rather than
    /// one program on two platforms. Linux and Windows load the kernel driver: there is no process
    /// at all, only `wg0`. macOS runs the `wireguard-go` userspace daemon, whose command line reads
    /// `wireguard-go utun`. Neither signal alone can see both, so a service may name either and up
    /// means "one of them answered".
    pub iface: String,
    /// How often this one service is checked, in seconds. `0` means "every wave", which is the
    /// behaviour every existing config has and therefore the default.
    ///
    /// A cheap HTTP check is fine every 30 s; a `file_age` probe watching a nightly job is not, and
    /// running it every wave only to say "still 20 hours old" costs a wakeup and a row for nothing.
    /// A service that is not due keeps its last recorded state rather than being reported as down,
    /// because "we did not look" is not a failure.
    pub every_s: u64,
}

#[derive(Debug, Clone, Default)]
pub struct Sink {
    pub kind: String,
    /// Off means configured but silent. The block stays so an operator can switch a route back on
    /// without retyping it, which is why this is a field rather than "present means enabled".
    pub enabled: bool,
    pub url: String,
    pub topic: String,
    /// Where a Telegram message goes: a chat id, or `@channelname`.
    ///
    /// Its own field rather than a reused `topic` because the two mean different things — a topic is
    /// a name on an ntfy server, a chat id is a numeric address inside Telegram — and writing one
    /// into the other would be a lie in the config file.
    pub chat_id: String,
    pub token_env: String,
    /// Off means this route goes straight out, which is the default on purpose: an alert routed
    /// through the tunnel it is watching goes silent during exactly the outage that matters (I8).
    pub use_proxy: bool,
    /// `x.x.x.x:yyyy`, for the SOCKS-speaking routes. Kept because a proxy is a node-wide choice and
    /// an HTTP endpoint alone cannot serve every path.
    pub socks_proxy: String,
    /// `x.x.x.x:yyyy`, for the HTTP sinks (ntfy, webhook, telegram).
    pub http_proxy: String,
}

impl Config {
    /// The route for a sink type whose identity lives outside the config file.
    ///
    /// Telegram keeps its token and chats in the database rather than in a config block, so "no
    /// block" must not be read as "not configured" — doing that silently dropped every alert.
    ///
    /// The stand-in inherits the node's proxy, which the Proxy tab writes into every sink: a send
    /// with no proxy cannot reach Telegram where it is blocked.
    pub fn route_for(&self, kind: &str) -> Sink {
        if let Some(s) = self.sinks.iter().find(|s| s.kind == kind) {
            return s.clone();
        }
        let donor = self
            .sinks
            .iter()
            .find(|s| s.use_proxy && (!s.http_proxy.is_empty() || !s.socks_proxy.is_empty()));
        Sink {
            kind: kind.to_string(),
            enabled: true,
            use_proxy: donor.map(|s| s.use_proxy).unwrap_or(false),
            http_proxy: donor.map(|s| s.http_proxy.clone()).unwrap_or_default(),
            socks_proxy: donor.map(|s| s.socks_proxy.clone()).unwrap_or_default(),
            ..Default::default()
        }
    }

    /// The Telegram route, or a stand-in carrying the node's proxy settings.
    pub fn telegram_sink(&self) -> Sink {
        self.route_for("telegram")
    }
}

#[cfg(test)]
mod default_config_tests {
    use super::*;

    /// Two fresh machines must not share a node id. `local` was the default for every install, so
    /// the second tail to report replaced the first on the head: one device, no picker, services
    /// flickering as the two overwrote each other.
    #[test]
    fn a_fresh_config_names_the_machine_not_local() {
        let dir = std::env::temp_dir().join(format!("of-nodeid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("config.toml");

        write_default_if_absent(&f);
        let cfg = load(Some(&f)).unwrap();
        assert_ne!(cfg.node_id, "local", "a fresh config must not claim the shared id");
        assert_eq!(cfg.node_id, slug_id(&hostname()), "it is derived from the hostname");

        // A hostname becomes something a roster can read.
        assert_eq!(slug_id("Mahyars-Mac-mini.local"), "mahyars-mac-mini-local");
        assert_eq!(slug_id("Mahyar-Linux"), "mahyar-linux");
        assert_eq!(slug_id("---"), "local", "nothing usable falls back");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A first run writes the token a tail needs to join a head, and points the config at it.
    ///
    /// Without it the pairing request was refused with "neither token_file nor token_env is
    /// configured", which is a dead end for anyone who installed the binary and nothing else.
    #[test]
    fn a_first_run_writes_a_token_and_points_at_it() {
        let dir = std::env::temp_dir().join(format!("of-token-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("config.toml");

        assert!(write_default_if_absent(&f), "a clean directory gets a config");
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(text.contains("token_file = "), "the config names a token: {text}");
        assert!(!text.contains("# token_file = \"/path/to/token\""), "the line is uncommented");

        let token = dir.join("token");
        assert!(token.exists(), "the token file is written");
        let raw = std::fs::read_to_string(&token).unwrap();
        assert_eq!(raw.trim().len(), 64, "32 bytes of hex");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&token).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "a token is owner-only: {mode:o}");
        }

        // A second run must not replace it: the head stores a digest, so a new token silently
        // unenrols the machine.
        assert!(!write_default_if_absent(&f), "an existing config is never overwritten");
        assert_eq!(std::fs::read_to_string(&token).unwrap(), raw, "the token survives");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A write that does not move the mtime still reloads.
    ///
    /// Timestamps have finite resolution, and two writes inside one tick left the stamp identical, so
    /// a service added from Settings stayed on disk and out of the running config until something
    /// else touched the file. That is the "0 services" flicker: the wave thread kept its old list.
    #[test]
    fn a_same_mtime_write_is_still_seen() {
        let dir = std::env::temp_dir().join(format!("of-stamp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("c.toml");
        std::fs::write(&f, "[serve]\nport = 8770\n").unwrap();

        let mut w = Watcher::new(Some(&f)).unwrap();
        assert_eq!(w.refresh().services.len(), 0);

        let before = std::fs::metadata(&f).unwrap().modified().unwrap();
        std::fs::write(
            &f,
            "[serve]\nport = 8770\n\n[[service]]\nid = \"added\"\nprobe = \"tcp\"\ntarget = \"127.0.0.1:1\"\n",
        )
        .unwrap();
        // Force the mtime back so only the length differs, which is exactly the case mtime alone
        // missed.
        let _ = filetime_set(&f, before);
        assert_eq!(w.refresh().services.len(), 1, "a longer file is a change, mtime or not");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Set a file's mtime, so a test can build the case timestamps cannot express.
    fn filetime_set(path: &std::path::Path, when: std::time::SystemTime) -> std::io::Result<()> {
        use std::fs::OpenOptions;
        let f = OpenOptions::new().write(true).open(path)?;
        f.set_modified(when)
    }

    /// A serving node accepts reports on the next port up unless told otherwise.
    ///
    /// This was absent-key-means-none, which made every fresh install a head nothing could report
    /// to and no scan would offer.
    #[test]
    fn a_serving_node_gets_a_report_listener_by_default() {
        let dir = std::env::temp_dir().join(format!("of-reportport-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("c.toml");

        std::fs::write(&f, "[serve]\nenabled = true\nport = 8770\n").unwrap();
        assert_eq!(load(Some(&f)).unwrap().report_port, Some(8771), "default is port + 1");

        std::fs::write(&f, "[serve]\nenabled = true\nport = 9000\n").unwrap();
        assert_eq!(load(Some(&f)).unwrap().report_port, Some(9001), "follows the dashboard port");

        std::fs::write(&f, "[serve]\nenabled = true\nport = 8770\nreport_port = 0\n").unwrap();
        assert_eq!(load(Some(&f)).unwrap().report_port, None, "an explicit 0 still means none");

        std::fs::write(&f, "[serve]\nenabled = true\nport = 8770\nreport_port = 9500\n").unwrap();
        assert_eq!(load(Some(&f)).unwrap().report_port, Some(9500), "a written value wins");

        std::fs::write(&f, "[serve]\nenabled = false\n").unwrap();
        assert_eq!(load(Some(&f)).unwrap().report_port, None, "a tail has nothing to report to");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The defect this guards: `install` told a new user to "start the binary once (it writes
    /// defaults)", and no code path ever wrote one — so a clean machine could not install at all.
    #[test]
    fn a_missing_config_is_written_on_first_use() {
        let dir = std::env::temp_dir().join(format!("of-defaultcfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("nested").join("config.toml");

        assert!(!path.exists());
        assert!(write_default_if_absent(&path), "should report that it created the file");
        assert!(path.exists());

        // And what it wrote has to parse, or the first run fails a different way.
        let parsed = load(Some(&path)).expect("the default config must be valid");
        assert!(parsed.port > 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An existing file is the operator's, comments and all. Never rewrite it.
    #[test]
    fn an_existing_config_is_never_overwritten() {
        let dir = std::env::temp_dir().join(format!("of-defaultcfg-keep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "# mine\npoll_interval = 45\n").unwrap();

        assert!(!write_default_if_absent(&path), "should not claim to have written it");
        assert!(std::fs::read_to_string(&path).unwrap().contains("45"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod route_for_tests {
    use super::*;

    /// Parse a real config file: the load path is what has to behave, not a hand-built struct.
    fn cfg_with(sinks: &str) -> Config {
        let dir = std::env::temp_dir().join(format!(
            "of-routefor-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            format!("[node]\nid = \"n\"\n\n[serve]\nenabled = false\n\n{sinks}"),
        )
        .unwrap();
        let c = load(Some(&path)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        c
    }

    /// Telegram keeps its identity outside the config file, so a missing block must never mean
    /// "not configured". Getting this wrong silently dropped every alert.
    #[test]
    fn a_route_exists_without_a_config_block() {
        let c = cfg_with("");
        assert_eq!(c.route_for("telegram").kind, "telegram");
        // Enabled, so deliver() does not skip it.
        assert!(c.route_for("telegram").enabled);
    }

    #[test]
    fn a_stand_in_inherits_the_node_proxy() {
        let c = cfg_with(
            "[[sink]]\ntype = \"ntfy\"\nuse_proxy = true\n\
             http_proxy = \"192.0.2.10:8080\"\nsocks_proxy = \"192.0.2.10:1080\"\n",
        );
        let tg = c.route_for("telegram");
        assert!(tg.use_proxy);
        assert_eq!(tg.http_proxy, "192.0.2.10:8080");
    }

    #[test]
    fn a_real_block_wins_over_the_stand_in() {
        let c = cfg_with("[[sink]]\ntype = \"telegram\"\nchat_id = \"42\"\n");
        assert_eq!(c.route_for("telegram").chat_id, "42");
    }
}

/// Where Portainer is, and the key to ask it with.
///
/// The key is a path, never the key: a config file with a secret in it is a config file that gets
/// committed. Portainer's own API keys are created under My account → Access tokens.
#[derive(Debug, Clone, Default)]
pub struct Portainer {
    pub url: String,
    pub token_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct Config {
    pub path: Option<PathBuf>,
    pub node_id: String,
    pub node_name: String,
    pub serve: bool,
    pub bind: String,
    pub port: u16,
    pub poll_interval: u64,
    pub db_path: PathBuf,
    /// When a tail has no `[[service]]` blocks, discover them from what the machine is running.
    /// A head never discovers: it probes what the operator chose.
    pub discover: bool,
    /// A second plain-HTTP listener for tail reports. `None` disables it.
    ///
    /// Tails live on a LAN and should not manage certificates; a phone installing a PWA needs
    /// TLS. Running both at once is the normal case, and the config says so explicitly rather
    /// than making the operator choose.
    pub report_port: Option<u16>,
    /// Where this node reports, e.g. `http://head:8771`. `None` means this process does not report.
    ///
    /// One binary is both roles: serving and reporting are independent settings, so a node can do
    /// both, either, or neither. This replaced the `report --to` CLI flag, which could only ever
    /// make a process do the second thing.
    pub report_to: Option<String>,
    /// The head's display name, learned from its answers and kept. Needed at the moment the head
    /// cannot resend it, which is the moment an alert is being written.
    pub head_name: Option<String>,
    /// PEM certificate and key. Imported by the operator, never minted by this program: it
    /// terminates TLS and nothing else.
    ///
    /// In the config rather than only as flags because an installed service cannot pass flags, and
    /// a certificate that does not survive a reboot is not a certificate you can use.
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    /// Name of the environment variable holding this node's token. Never the token itself: a
    /// config file with a secret in it is a config file that gets committed.
    pub token_env: String,
    /// Path to a file holding the token, for when there is no shell to put it in an environment.
    ///
    /// A launchd or systemd service gets no login environment, so `token_env` cannot work
    /// unattended. The file must be mode 600; installation warns if it is not.
    pub token_file: Option<PathBuf>,
    /// Portainer, when this machine runs one. Container states come from its API rather than from a
    /// socket, so nothing here needs the docker group or a privileged read.
    pub portainer: Option<Portainer>,
    /// Page when this machine's disk passes a threshold.
    ///
    /// `None` is the default and means no alert, which is what every existing config gets: a
    /// monitoring tool that starts paging about something the operator never asked it to watch is
    /// worse than one that says nothing. Two numbers, not one, because a single threshold flaps at
    /// the boundary and turns one full disk into a stream of messages.
    pub disk_alert_pct: Option<u8>,
    /// Below this, the alert is considered over. Defaults to `disk_alert_pct - 5` when unset, and is
    /// clamped so it can never sit above the threshold it is supposed to clear.
    pub disk_clear_pct: Option<u8>,
    /// Page when a service's certificate is `21` days from expiry, then again at `7`.
    ///
    /// Off by default. The card already turns amber at three weeks; this is the part that reaches a
    /// phone, and an operator who wants that says so.
    pub cert_alert: bool,
    pub services: Vec<Service>,
    pub sinks: Vec<Sink>,
    /// Recurring windows that silence alerts without stopping the probes.
    ///
    /// Empty is the default and reproduces the previous behaviour exactly: an install that never
    /// mentioned quiet hours keeps alerting at 3 a.m.
    pub quiet: Vec<crate::quiet::Quiet>,
    /// Nightly upload of this install's own archive to Google Drive. Off unless configured.
    pub drive: crate::drive::DriveSettings,
}

impl Config {
    pub fn service_ids(&self) -> HashSet<&str> {
        self.services.iter().map(|s| s.id.as_str()).collect()
    }

    /// Resolve this node's token, or say precisely why it cannot be resolved.
    ///
    /// One resolver for both roles: a head and a tail that disagreed about where the token lives
    /// would be a config that authenticates on one machine and not the other. The file wins when
    /// both are set, because the file is the only thing that works without a shell.
    pub fn token(&self) -> Result<String, String> {
        if let Some(p) = &self.token_file {
            let text = fs::read_to_string(p)
                .map_err(|e| format!("cannot read token_file {}: {e}", p.display()))?;
            let t = text.trim().to_string();
            if t.is_empty() {
                return Err(format!("token_file {} is empty", p.display()));
            }
            return Ok(t);
        }
        if self.token_env.trim().is_empty() {
            return Err("neither token_file nor token_env is configured".into());
        }
        match std::env::var(self.token_env.trim()) {
            Ok(t) if !t.trim().is_empty() => Ok(t.trim().to_string()),
            _ => Err(format!("environment variable {} is unset or empty", self.token_env.trim())),
        }
    }
}

fn env_or(var: &str, fallback: PathBuf) -> PathBuf {
    match std::env::var(var) {
        Ok(v) if !v.is_empty() => PathBuf::from(v),
        _ => fallback,
    }
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()))
}

pub fn config_home() -> PathBuf {
    if cfg!(target_os = "macos") {
        return home().join("Library").join("Application Support").join("observer-frog");
    }
    if cfg!(windows) {
        let base = std::env::var("APPDATA").map(PathBuf::from).unwrap_or_else(|_| home().join("AppData").join("Roaming"));
        return base.join("observer-frog");
    }
    env_or("XDG_CONFIG_HOME", home().join(".config")).join("observer-frog")
}

pub fn state_home() -> PathBuf {
    if cfg!(target_os = "macos") {
        return config_home();
    }
    if cfg!(windows) {
        let base = std::env::var("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|_| home().join("AppData").join("Local"));
        return base.join("observer-frog");
    }
    env_or("XDG_STATE_HOME", home().join(".local").join("state")).join("observer-frog")
}

pub fn default_path() -> PathBuf {
    config_home().join("config.toml")
}

pub fn default_db_path() -> PathBuf {
    state_home().join("status.db")
}

/// A hostname turned into a node id: lowercase, alphanumerics and dashes.
///
/// `Mahyars-Mac-mini.local` becomes `mahyars-mac-mini`, which is stable across reboots and readable
/// in a roster. Falls back to `local` only if the hostname holds nothing usable.
pub fn slug_id(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() { "local".to_string() } else { trimmed }
}

pub fn hostname() -> String {
    // sysinfo's hostname is portable and needs no libc call of our own.
    sysinfo::System::host_name().unwrap_or_else(|| "localhost".to_string())
}

fn str_of(v: Option<&toml::Value>) -> String {
    v.and_then(|x| x.as_str()).unwrap_or("").to_string()
}

fn int_of(v: Option<&toml::Value>) -> i64 {
    v.and_then(|x| x.as_integer()).unwrap_or(0)
}

fn float_of(v: Option<&toml::Value>) -> Option<f64> {
    v.and_then(|x| x.as_float().or_else(|| x.as_integer().map(|i| i as f64)))
}

fn bool_of(v: Option<&toml::Value>, fallback: bool) -> bool {
    v.and_then(|x| x.as_bool()).unwrap_or(fallback)
}

/// Accept both `[[service]]` (array of tables) and a single `[service]` table.
fn tables<'a>(value: Option<&'a toml::Value>, field: &str, where_: &str) -> Result<Vec<&'a toml::Table>, ConfigError> {
    match value {
        None => Ok(vec![]),
        Some(toml::Value::Table(t)) => Ok(vec![t]),
        Some(toml::Value::Array(a)) => {
            let mut out = Vec::with_capacity(a.len());
            for v in a {
                match v {
                    toml::Value::Table(t) => out.push(t),
                    _ => return Err(ConfigError(format!("{where_}: {field} must be a table or an array of tables"))),
                }
            }
            Ok(out)
        }
        Some(_) => Err(ConfigError(format!("{where_}: {field} must be a table or an array of tables"))),
    }
}

/// The port a service listens on, read off its target when the config does not state it.
///
/// `ports` used to be free text nobody filled in, so every card showed no port. The target
/// already carries it (`http://host:3009/`, `127.0.0.1:22`), so deriving it means a discovered
/// service and a hand-written one both report the truth.
pub fn port_of(target: &str) -> String {
    let rest = match target.find("://") {
        Some(i) => &target[i + 3..],
        None => target,
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.starts_with('[') {
        return authority.rsplit_once("]:").map(|(_, p)| p.to_string()).unwrap_or_default();
    }
    match authority.rsplit_once(':') {
        Some((_, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => p.to_string(),
        _ => String::new(),
    }
}

fn as_service(raw: &toml::Table, where_: &str) -> Result<Service, ConfigError> {
    let sid = str_of(raw.get("id")).trim().to_string();
    if sid.is_empty() {
        return Err(ConfigError(format!("{where_}: service without an id")));
    }
    let probe = str_of(raw.get("probe")).trim().to_string();
    if !PROBES.contains(&probe.as_str()) {
        return Err(ConfigError(format!(
            "{where_}: service '{sid}' has probe {probe:?}; expected one of {}",
            PROBES.join(", ")
        )));
    }
    let target = str_of(raw.get("target")).trim().to_string();
    // A push monitor has nothing to dial: the operator's script calls us. Every other probe needs
    // somewhere to look, so the requirement stays for those.
    if target.is_empty() && probe != "push" {
        return Err(ConfigError(format!("{where_}: service '{sid}' has no target")));
    }
    if probe == "push" && int_of(raw.get("max_age_s")) <= 0 {
        return Err(ConfigError(format!(
            "{where_}: push service '{sid}' needs max_age_s, the window a beat stays good for"
        )));
    }
    let name = match raw.get("name") {
        Some(v) => str_of(Some(v)),
        None => sid.clone(),
    };
    let group = match raw.get("group") {
        Some(v) => str_of(Some(v)),
        None => "Services".to_string(),
    };
    let derived_port = port_of(&target);
    Ok(Service {
        id: sid,
        probe,
        target,
        name,
        group,
        category: str_of(raw.get("category")),
        expect_status: parse_status_list(raw.get("expect_status")),
        contains: str_of(raw.get("contains")),
        field: str_of(raw.get("field")),
        max_age_s: int_of(raw.get("max_age_s")),
        timeout: float_of(raw.get("timeout")).unwrap_or(DEFAULT_PROBE_TIMEOUT),
        ports: {
            let explicit = str_of(raw.get("ports"));
            if explicit.is_empty() { derived_port } else { explicit }
        },
        iface: str_of(raw.get("iface")),
        every_s: raw
            .get("every_s")
            .and_then(|v| v.as_integer())
            .filter(|n| *n >= 0)
            .unwrap_or(0) as u64,
    })
}

fn as_sink(raw: &toml::Table, where_: &str) -> Result<Sink, ConfigError> {
    let kind = str_of(raw.get("type")).trim().to_string();
    if !SINK_TYPES.contains(&kind.as_str()) {
        return Err(ConfigError(format!(
            "{where_}: unknown sink type {kind:?}; expected one of {}",
            SINK_TYPES.join(", ")
        )));
    }
    Ok(Sink {
        kind,
        // Absent means enabled, so every config written before this field existed keeps publishing.
        // The writer always writes it explicitly, so absence can only ever mean "old config".
        enabled: bool_of(raw.get("enabled"), true),
        url: str_of(raw.get("url")),
        topic: str_of(raw.get("topic")),
        chat_id: str_of(raw.get("chat_id")),
        token_env: str_of(raw.get("token_env")),
        use_proxy: bool_of(raw.get("use_proxy"), false),
        socks_proxy: str_of(raw.get("socks_proxy")),
        http_proxy: str_of(raw.get("http_proxy")),
    })
}

/// What a config looks like before the operator has written one.
///
/// Embedded rather than copied at install time so the binary carries it: `install` told the operator
/// to "start the binary once (it writes defaults)", which was not true -- no path ever wrote a file,
/// so a clean machine could not install at all.
pub const DEFAULT_CONFIG: &str = include_str!("../../config.example.toml");

/// Write `DEFAULT_CONFIG` to `path` if nothing is there. Returns true when it created the file.
///
/// Never overwrites: an existing file is the operator's, including its comments.
/// Write a fresh config with the operator's choices already in it.
///
/// The wizard asks for a port and a bind, so it has to be able to say so. Rewriting the default file
/// text is the wrong way round; this replaces the two lines that exist in `DEFAULT_CONFIG` and leaves
/// everything else, comments included, exactly as shipped.
pub fn write_config_with(path: &Path, port: u16, bind: &str) -> bool {
    if let Some(parent) = path.parent() {
        if fs::create_dir_all(parent).is_err() {
            return false;
        }
    }
    let mut text = DEFAULT_CONFIG.to_string();
    text = text.replace("port = 8770", &format!("port = {port}"));
    text = text.replace("bind = \"0.0.0.0\"", &format!("bind = \"{bind}\""));
    fs::write(path, text).is_ok()
}

pub fn write_default_if_absent(path: &Path) -> bool {
    if path.exists() {
        return false;
    }
    if let Some(parent) = path.parent() {
        if fs::create_dir_all(parent).is_err() {
            return false;
        }
    }
    // A tail cannot pair without a token, and pairing is the only way a second machine joins. That
    // used to mean every operator met "neither token_file nor token_env is configured" and went
    // hunting for a shell command. Everything else about a first run is automatic; so is this.
    // The written file names this machine, not a placeholder every install shares.
    let mut text = DEFAULT_CONFIG.replace("id = \"local\"", &format!("id = \"{}\"", slug_id(&hostname())));
    if let Some(tf) = ensure_token_file(path) {
        text = text.replace(
            "# token_file = \"/path/to/token\"",
            &format!("token_file = \"{}\"", tf.display()),
        );
    }
    fs::write(path, text).is_ok()
}

/// Create this node's report token beside its config, and return the path.
///
/// Written once and never regenerated: the head stores a digest of it, so replacing it silently
/// unenrols the machine from every head it had joined. Returns `None` when there is no randomness
/// or no directory to write into, which leaves the config exactly as shipped.
pub fn ensure_token_file(config_path: &Path) -> Option<PathBuf> {
    let dir = config_path.parent()?;
    let token_path = dir.join("token");
    if token_path.exists() {
        return Some(token_path);
    }
    let bytes = crate::auth::random_bytes(32)?;
    let hex = crate::auth::hex(&bytes);
    fs::write(&token_path, format!("{hex}\n")).ok()?;
    // A token is a credential. Owner read and write only, on every platform that has modes.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600));
    }
    Some(token_path)
}

/// Read the config, or return defaults when the file does not exist (zero-config boot).
pub fn load(path: Option<&Path>) -> Result<Config, ConfigError> {
    let p = path.map(PathBuf::from).unwrap_or_else(default_path);
    let exists = p.is_file();
    let where_ = p.display().to_string();

    let raw: toml::Table = if exists {
        let text = fs::read_to_string(&p)
            .map_err(|e| ConfigError(format!("{where_}: {e}")))?;
        text.parse::<toml::Table>()
            .map_err(|e| ConfigError(format!("{where_}: {e}")))?
    } else {
        toml::Table::new()
    };

    let node = raw.get("node").and_then(|v| v.as_table());
    let serve_cfg = raw.get("serve").and_then(|v| v.as_table());

    let mut services = Vec::new();
    for t in tables(raw.get("service"), "service", &where_)? {
        services.push(as_service(t, &where_)?);
    }

    // A tail with no explicit list asks the machine what it is running. A head does not: it
    // probes what the operator chose, and discovering on a head would silently add services the
    // operator never asked for.
    // Same resolution the `serve` field uses, so `serve = false` disables serving everywhere it
    // is consulted rather than in one place only.
    let serve_enabled = raw
        .get("serve")
        .and_then(|v| v.as_bool())
        .or_else(|| serve_cfg.and_then(|t| t.get("enabled")).and_then(|v| v.as_bool()))
        .unwrap_or(true);
    let discover = raw
        .get("discover")
        .and_then(|v| v.as_bool())
        .unwrap_or(!serve_enabled && services.is_empty());
    let mut seen = HashSet::new();
    let mut dupes: Vec<String> = Vec::new();
    for s in &services {
        if !seen.insert(s.id.clone()) {
            dupes.push(s.id.clone());
        }
    }
    if !dupes.is_empty() {
        dupes.sort();
        return Err(ConfigError(format!("{where_}: duplicate service id(s): {}", dupes.join(", "))));
    }

    let mut sinks = Vec::new();
    for t in tables(raw.get("sink"), "sink", &where_)? {
        sinks.push(as_sink(t, &where_)?);
    }

    // Quiet hours. A malformed window refuses the whole config rather than being skipped: a schedule
    // that silently fails to parse means alerts at 3 a.m., which is what the feature prevents.
    let mut quiet = Vec::new();
    for t in tables(raw.get("quiet"), "quiet", &where_)? {
        quiet.push(crate::quiet::from_table(t, &where_)?);
    }
    // `[backup.drive]`: a nested table, so it is looked up rather than iterated as an array.
    let drive = crate::drive::DriveSettings::from_table(
        raw.get("backup").and_then(|v| v.as_table()).and_then(|b| b.get("drive"))
            .and_then(|v| v.as_table()),
    )?;

    // A stable id per machine, not the constant `local`.
    //
    // `local` was the default for every install, so two fresh machines held the same node id. The
    // head keys its roster on that id, so the second machine to report replaced the first: one card
    // in the list, the device picker hidden because it needs two, and services appearing and
    // vanishing as the two tails overwrote each other's rows. Two days ago this could not happen,
    // because a tail had no token until the operator created one, so nobody got as far as pairing a
    // second fresh install.
    let node_id = match node.and_then(|t| t.get("id")) {
        Some(v) if !str_of(Some(v)).trim().is_empty() => {
            let given = str_of(Some(v));
            // An explicit `local` in an existing file is left alone: it is what that machine has
            // always reported as.
            given
        }
        _ => slug_id(&hostname()),
    };
    // A blank name means "use this machine's hostname", which is what config.example.toml
    // documents. Taking the empty string literally left the dashboard with no device name.
    let node_name = match node.and_then(|t| t.get("name")) {
        Some(v) if !str_of(Some(v)).trim().is_empty() => str_of(Some(v)),
        _ => hostname(),
    };
    // Resolved here, before the report port, because the documented default for the report port is
    // "the dashboard port plus one".
    let dashboard_port = match int_of(serve_cfg.and_then(|t| t.get("port"))) {
        0 => DEFAULT_PORT,
        n if n > 0 && n <= 65535 => n as u16,
        _ => DEFAULT_PORT,
    };
    // A serving node also accepts reports, on the next port up, unless the config says otherwise.
    //
    // An absent key used to mean "no report listener" as well as an explicit 0. That made every
    // fresh install a head with no report port: tails had nowhere to send, `/api/heads` filtered it
    // out of every scan because it only offers machines that advertise one, and the two machines
    // could never see each other. Explicit 0 still means what it says.
    let report_port_key = serve_cfg.and_then(|t| t.get("report_port"));
    let report_port = match report_port_key {
        None => {
            if serve_enabled {
                Some(dashboard_port.saturating_add(1))
            } else {
                None
            }
        }
        Some(_) => match int_of(report_port_key) {
            0 => None,
            n if n > 0 && n <= 65535 => Some(n as u16),
            _ => None,
        },
    };
    let poll_interval = match int_of(raw.get("poll_interval")) {
        0 => DEFAULT_POLL_INTERVAL,
        n => check_poll_interval(n.max(1) as u64)
            .map_err(|e| ConfigError(format!("{where_}: {e}")))?,
    };
    let db_path = match raw.get("db_path").and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => PathBuf::from(s),
        _ => default_db_path(),
    };

    // A node that reports to itself would double-count its own samples and never show its own
    // local view, so refuse it here rather than loop at runtime.
    // TLS paths are validated here only for being a pair; whether the files parse and match each
    // other is the listener's job, because that is where they are opened.
    let tls_cert = str_of(raw.get("tls_cert")).trim().to_string();
    let tls_key = str_of(raw.get("tls_key")).trim().to_string();
    if tls_cert.is_empty() != tls_key.is_empty() {
        return Err(ConfigError(format!(
            "{where_}: tls_cert and tls_key must be set together, or neither"
        )));
    }

    let report_to = match str_of(raw.get("report_to")) {
        s if s.trim().is_empty() => None,
        s => {
            let addr = s.trim().trim_end_matches('/').to_string();
            let self_port = int_of(serve_cfg.and_then(|t| t.get("report_port")))
                .max(int_of(serve_cfg.and_then(|t| t.get("port"))));
            let points_at_self = addr
                .rsplit(':')
                .next()
                .and_then(|p| p.parse::<u16>().ok())
                .map(|p| self_port > 0 && p as i64 == self_port)
                .unwrap_or(false)
                && (addr.contains("127.0.0.1") || addr.contains("localhost") || addr.contains("0.0.0.0"));
            if points_at_self {
                return Err(ConfigError(format!(
                    "{where_}: report_to {addr} points at this node's own port; a node cannot report to itself"
                )));
            }
            Some(addr)
        }
    };
    let token_env = str_of(raw.get("token_env")).trim().to_string();
    let token_file = match str_of(raw.get("token_file")).trim() {
        "" => None,
        s => Some(PathBuf::from(s)),
    };

    // Portainer is optional: absent means this machine has none, and the discovery list simply
    // gains nothing. A url without a key is a misconfiguration worth failing on early.
    let portainer = match raw.get("portainer").and_then(|v| v.as_table()) {
        None => None,
        Some(t) => {
            let url = str_of(t.get("url")).trim().to_string();
            if url.is_empty() {
                None
            } else {
                let token_file = t.get("token_file").and_then(|v| v.as_str()).map(PathBuf::from);
                Some(Portainer { url: url.trim_end_matches('/').to_string(), token_file })
            }
        }
    };

    Ok(Config {
        path: if exists { Some(p) } else { None },
        node_id,
        node_name,
        // `serve = false` at the top level is the documented tail form, but this used to read
        // only `[serve] enabled`. A tail written that way silently ran as a head: it bound a port
        // it never needed and skipped discovery. Accept both, preferring the explicit table key.
        serve: match raw.get("serve").and_then(|v| v.as_bool()) {
            Some(b) => b,
            None => bool_of(serve_cfg.and_then(|t| t.get("enabled")), true),
        },
        // Wide by default. The dashboard refuses to open until the default password is replaced, so
        // binding to every interface is not an open door; and a loopback-only default meant a fresh
        // install was invisible to the phone, the other machines and the head, which is the whole
        // point of the program.
        bind: match serve_cfg.and_then(|t| t.get("bind")) {
            Some(v) => str_of(Some(v)),
            None => "0.0.0.0".to_string(),
        },
        port: dashboard_port,
        poll_interval,
        db_path,
        discover,
        report_port,
        report_to,
        portainer,
        // Read as written; absent means off. The clear mark defaults to five points below the
        // threshold, which is wide enough to stop a disk hovering at the line from flapping, and is
        // clamped so a clear mark can never sit above the mark that raises the alarm.
        disk_alert_pct: raw
            .get("disk_alert_pct")
            .and_then(|v| v.as_integer())
            .filter(|n| (1..=100).contains(n))
            .map(|n| n as u8),
        disk_clear_pct: raw
            .get("disk_clear_pct")
            .and_then(|v| v.as_integer())
            .filter(|n| (0..=100).contains(n))
            .map(|n| n as u8),
        cert_alert: raw.get("cert_alert").and_then(|v| v.as_bool()).unwrap_or(false),
        head_name: {
            let n = str_of(raw.get("head_name")).trim().to_string();
            (!n.is_empty()).then_some(n)
        },
        tls_cert: if tls_cert.is_empty() { None } else { Some(PathBuf::from(tls_cert)) },
        tls_key: if tls_key.is_empty() { None } else { Some(PathBuf::from(tls_key)) },
        token_env,
        token_file,
        services,
        sinks,
        quiet,
        drive,
    })
}

/// Add every catalog service this machine is running to `services`, keeping what is already there.
///
/// One function, because three places need the same answer and they drifted apart when each had
/// its own copy: `runtime::run` at boot, `tail::run` for the one-shot reporter, and `Watcher::refresh`
/// on every reload. The refresh case was the costly one — it returned the file's list alone, so
/// discovered services vanished a wave after boot while the node kept reporting the rest.
///
/// Explicit entries win on id, so a port chosen by hand is never overwritten by the catalog default.
pub fn merge_discovery(mut services: Vec<Service>, discover: bool) -> Vec<Service> {
    if !discover {
        return services;
    }
    let Ok(entries) = crate::catalog::load(None) else { return services };
    for svc in crate::discover::discover(&entries, "127.0.0.1") {
        if !services.iter().any(|s| s.id == svc.id) {
            services.push(svc);
        }
    }
    services
}

/// Holds the current config and swaps it when the file's stamp changes.
pub struct Watcher {
    pub config: Config,
    path: Option<PathBuf>,
    /// `(mtime, length)` of the file as last read. See `stat` for why both.
    stamp: Option<(Option<std::time::SystemTime>, u64)>,
    pub error: Option<String>,
}

impl Watcher {
    pub fn new(path: Option<&Path>) -> Result<Self, ConfigError> {
        let config = load(path)?;
        let file = config.path.clone();
        let stamp = file.as_ref().and_then(|p| {
            let meta = fs::metadata(p).ok()?;
            Some((meta.modified().ok(), meta.len()))
        });
        Ok(Self { config, path: file, stamp, error: None })
    }

    /// What the file looks like now: size plus mtime.
    ///
    /// mtime alone is not enough. Two writes inside one timestamp tick, or a filesystem with coarse
    /// resolution, leave the mtime identical and the watcher never reloads — so a service added from
    /// Settings stayed in the file and out of the running config until something else touched it. The
    /// length catches the common case (a service block changes the size) without reading the file
    /// every tick.
    fn stat(&self) -> Option<(Option<std::time::SystemTime>, u64)> {
        self.path.as_ref().and_then(|p| {
            let meta = fs::metadata(p).ok()?;
            Some((meta.modified().ok(), meta.len()))
        })
    }

    /// Re-read the file when it changes, and merge discovery into the result.
    ///
    /// The merge is the point. Discovery adds services the config file does not name, so a reload
    /// that returned the file's contents alone silently dropped every one of them on the first
    /// wave after boot: the node kept reporting, but only the handful of services that happened to
    /// be written down, and the head marked the rest "no longer reporting" four waves later. A
    /// reload has to rebuild the config the same way boot does, or the two disagree.
    /// Re-read the file when it changes. Nothing else.
    ///
    /// No discovery, and no rescan on a clock: the config is what the operator chose, so a reload
    /// returns exactly that. Discovery had been folded in here and it made the file and the running
    /// state disagree — the file said two services, the dashboard said fifteen, and the difference
    /// was whatever happened to be listening at the moment of the scan.
    pub fn refresh(&mut self) -> &Config {
        let stamp = self.stat();
        if stamp != self.stamp {
            self.stamp = stamp;
            let target = self.path.clone().unwrap_or_else(default_path);
            match load(Some(&target)) {
                Ok(c) => {
                    self.config = c;
                    self.error = None;
                }
                Err(e) => self.error = Some(e.0),
            }
        }
        &self.config
    }
}

#[cfg(test)]
mod default_tests {
    use super::*;

    /// A fresh install is reachable, and starts on its own.
    ///
    /// Both defaults drifted: the shipped example bound loopback, so a new machine was invisible to
    /// the phone and to its head until someone opened Settings, and installation was a second command
    /// people forgot. These are the defaults a new install ships with, asserted rather than described.
    #[test]
    fn the_wizard_can_write_its_choices_into_the_config() {
        let dir = std::env::temp_dir().join(format!("of-wizcfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let _ = std::fs::remove_file(&path);

        assert!(write_config_with(&path, 9100, "127.0.0.1"));
        let cfg = load(Some(&path)).expect("the written file parses");
        assert_eq!(cfg.port, 9100, "the chosen port must reach the file the service reads");
        assert_eq!(cfg.bind, "127.0.0.1", "and the chosen bind");
        // Everything else must survive: the wizard asks two questions, not all of them.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# observer-frog configuration"), "the shipped comments stay");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_fresh_config_binds_everywhere_and_serves() {
        let dir = std::env::temp_dir().join(format!("of-defaults-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let _ = std::fs::remove_file(&path);

        assert!(write_default_if_absent(&path), "a clean path gets a config");
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("bind = \"0.0.0.0\""), "the shipped example must bind wide: {written}");

        let cfg = load(Some(&path)).expect("the written file parses");
        assert_eq!(cfg.bind, "0.0.0.0", "a fresh install listens on every interface");
        assert!(cfg.serve, "a fresh install serves");

        // And with no key at all, the code falls back to the same answer.
        std::fs::write(&path, "[node]\nid = \"n\"\n").unwrap();
        let bare = load(Some(&path)).expect("a bare file parses");
        assert_eq!(bare.bind, "0.0.0.0", "the fallback must match the example");

        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod port_tests {
    use super::{check_poll_interval, load, port_of, Watcher};

    /// A reload returns the file, and nothing but the file.
    ///
    /// Discovery is an operator action, so the running config must equal what was written down. The
    /// regression this guards against is the opposite of the obvious one: a watcher that "helpfully"
    /// merged whatever it could discover made the dashboard show services the config never named,
    /// and those services alerted when they fell over. `refresh` must stay a plain re-read.
    #[test]
    fn a_reload_returns_exactly_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("tail.toml");
        std::fs::write(
            &f,
            "discover = true\nserve = false\n\n[[service]]\nid = \"explicit\"\nprobe = \"tcp\"\ntarget = \"127.0.0.1:1\"\n",
        )
        .unwrap();

        let mut w = Watcher::new(Some(&f)).unwrap();
        // Touch the file so the mtime moves and the watcher reloads.
        std::fs::write(
            &f,
            "discover = true\nserve = false\n\n[[service]]\nid = \"explicit\"\nprobe = \"tcp\"\ntarget = \"127.0.0.1:1\"\n\n# touched\n",
        )
        .unwrap();
        let after = w.refresh().services.len();

        // One service is written down, so one must be polled — even on a machine running a dozen
        // catalog services. Anything larger means the watcher discovered on its own initiative.
        assert_eq!(after, 1, "a reload must return exactly the file, not what it could discover");
        assert_eq!(
            after,
            load(Some(&f)).unwrap().services.len(),
            "the running config must match the file it was loaded from"
        );
    }

    #[test]
    fn a_top_level_serve_false_means_tail() {
        // The documented tail form. Reading only `[serve] enabled` made every such config run
        // as a head, binding a port and skipping discovery.
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("tail.toml");
        // The bounds exist for the dead man's switch: outside them the fixed five-minute threshold
        // is either meaningless or always true.
        assert!(check_poll_interval(15).is_ok());
        assert!(check_poll_interval(60).is_ok());
        let low = check_poll_interval(5).unwrap_err();
        assert!(low.contains("below the minimum"), "{low}");
        let high = check_poll_interval(600).unwrap_err();
        assert!(high.contains("above the maximum"), "{high}");

        std::fs::write(&f, "poll_interval = 5\n").unwrap();
        let refused = load(Some(&f)).unwrap_err();
        assert!(
            refused.0.contains("below the minimum"),
            "a bad interval must be refused at load, naming the range: {}",
            refused.0
        );

        std::fs::write(&f, "poll_interval = 600\n").unwrap();
        let refused = load(Some(&f)).unwrap_err();
        assert!(refused.0.contains("above the maximum"), "{}", refused.0);

        std::fs::write(&f, "poll_interval = 45\n").unwrap();
        assert_eq!(load(Some(&f)).unwrap().poll_interval, 45);

        std::fs::write(&f, "serve = false\nreport_to = \"http://head:8771\"\n[node]\nid = \"t\"\n").unwrap();
        let cfg = super::load(Some(&f)).unwrap();
        assert!(!cfg.serve, "serve = false must be honoured");
        assert!(cfg.discover, "a tail with no service list should discover");
    }

    #[test]
    fn reads_the_port_off_a_target() {
        // Every card used to show no port because it came from a config field nobody filled in.
        assert_eq!(port_of("http://127.0.0.1:3009/"), "3009");
        assert_eq!(port_of("127.0.0.1:22"), "22");
        assert_eq!(port_of("http://[::1]:8770/api/health"), "8770");
        assert_eq!(port_of("https://example.org/x"), "");
        assert_eq!(port_of(""), "");
    }
}
