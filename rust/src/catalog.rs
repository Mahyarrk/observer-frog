//! The service catalog: shipped data that compiles to probe kinds.
//!
//! An entry is a *template*, not a service. `instantiate()` turns one catalog row plus a user's
//! host/port into a `config::Service`. Ports are defaults, never identities.

use crate::config::{ConfigError, Service, PROBES};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct Entry {
    pub id: String,
    pub name: String,
    pub group: String,
    pub probe: String,
    pub default_port: u16,
    pub verify_path: String,
    pub verify_contains: String,
    /// `http` unless the service speaks TLS on its own port. Vaultwarden and Portainer both do,
    /// and assuming http probed them with a plain-text request that could only ever fail.
    pub scheme: String,
    pub process_match: String,
    /// An interface that proves this product is running, for the platforms where it has no process.
    pub iface: String,
    pub notes: String,
    /// Platforms this entry can exist on. Empty means every platform, which is why no existing
    /// entry changes behaviour: the field was added without a value, not with a default list.
    pub os: Vec<String>,
}

impl Entry {
    pub fn is_http(&self) -> bool {
        self.probe == "http"
    }

    /// An HTTP entry without a body signature can only be trusted by status code.
    pub fn has_signature(&self) -> bool {
        self.is_http() && !self.verify_contains.is_empty()
    }
}

/// The catalog ships beside the binary in the repo and is embedded at build time, so a
/// downloaded binary needs no data files next to it.
const EMBEDDED: &str = include_str!("../../catalog/services.toml");

pub fn load(path: Option<&Path>) -> Result<Vec<Entry>, ConfigError> {
    let (source, label) = match path {
        Some(p) => (
            std::fs::read_to_string(p).map_err(|_| ConfigError(format!("catalog not found at {}", p.display())))?,
            p.display().to_string(),
        ),
        None => (EMBEDDED.to_string(), "<embedded>".to_string()),
    };
    parse(&source, &label)
}

fn parse(source: &str, label: &str) -> Result<Vec<Entry>, ConfigError> {
    let doc: toml::Table = source
        .parse::<toml::Table>()
        .map_err(|e| ConfigError(format!("{label}: {e}")))?;

    let rows: Vec<toml::Table> = match doc.get("catalog") {
        Some(toml::Value::Array(a)) => a
            .iter()
            .filter_map(|v| v.as_table().cloned())
            .collect(),
        Some(toml::Value::Table(t)) => vec![t.clone()],
        _ => vec![],
    };

    let mut entries = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (i, r) in rows.iter().enumerate() {
        let get = |k: &str| -> String { r.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string() };
        let cid = get("id").trim().to_string();
        if cid.is_empty() {
            return Err(ConfigError(format!("{label}: catalog entry #{} has no id", i + 1)));
        }
        if !seen.insert(cid.clone()) {
            return Err(ConfigError(format!("{label}: duplicate catalog id {cid:?}")));
        }
        let probe = get("probe").trim().to_string();
        if !PROBES.contains(&probe.as_str()) {
            return Err(ConfigError(format!(
                "{label}: {cid}: probe {probe:?} is not one of {}",
                PROBES.join(", ")
            )));
        }
        let default_port = r.get("default_port").and_then(|v| v.as_integer()).unwrap_or(0);
        if (probe == "http" || probe == "tcp") && default_port == 0 {
            return Err(ConfigError(format!("{label}: {cid}: probe {probe} needs a default_port")));
        }
        // An HTTP entry without a body signature can only be trusted by status code, and a status
        // code is not an identity: macOS AirPlay answers 403 on port 5000, which a signature-less
        // Frigate entry read as "Frigate is degraded". Refusing the entry is the fix.
        let verify_contains = get("verify_contains").trim().to_string();
        if probe == "http" && verify_contains.is_empty() {
            return Err(ConfigError(format!(
                "{label}: {cid}: an http entry needs verify_contains — without it any listener on \
                 port {} would be mistaken for {cid}",
                default_port
            )));
        }
        let name = {
            let n = get("name");
            if n.is_empty() { cid.clone() } else { n }
        };
        let group = {
            let g = get("group");
            if g.is_empty() { "Services".to_string() } else { g }
        };
        entries.push(Entry {
            id: cid,
            name,
            group,
            probe,
            default_port: default_port.max(0) as u16,
            verify_path: get("verify_path"),
            verify_contains,
            process_match: get("process_match"),
            notes: get("notes"),
            iface: r.get("iface").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            scheme: r
                .get("scheme")
                .and_then(|v| v.as_str())
                .unwrap_or("http")
                .to_string(),
            os: match r.get("os") {
                Some(toml::Value::String(s)) => vec![s.to_lowercase()],
                Some(toml::Value::Array(a)) => a
                    .iter()
                    .filter_map(|v| v.as_str())
                    .map(|s| s.to_lowercase())
                    .collect(),
                _ => Vec::new(),
            },
        });
    }
    entries.sort_by(|a, b| a.group.cmp(&b.group).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    Ok(entries)
}

impl Entry {
    /// Does this entry belong on `target_os`? An entry with no `os` belongs everywhere.
    pub fn runs_on(&self, target_os: &str) -> bool {
        self.os.is_empty() || self.os.iter().any(|o| o == target_os)
    }
}

/// The entries that exist on the running platform, in catalog order.
///
/// Every surface that offers a service goes through this rather than the full list: a card for
/// something the machine cannot run reads "down" forever, which is a lie the dashboard tells every
/// time it refreshes.
pub fn for_this_platform(entries: &[Entry]) -> Vec<Entry> {
    let here = std::env::consts::OS;
    entries.iter().filter(|e| e.runs_on(here)).cloned().collect()
}

pub fn by_id<'a>(entries: &'a [Entry], cid: &str) -> Option<&'a Entry> {
    entries.iter().find(|e| e.id == cid)
}

/// Build a runnable Service from a catalog entry.
pub fn instantiate(entry: &Entry, host: &str, port: Option<u16>, instance: &str) -> Result<Service, ConfigError> {
    let sid = if instance.is_empty() {
        entry.id.clone()
    } else {
        format!("{}-{}", entry.id, instance)
    };
    match entry.probe.as_str() {
        "http" => {
            let p = port.unwrap_or(entry.default_port);
            Ok(Service {
                id: sid,
                probe: "http".into(),
                target: format!(
            "{}://{host}:{p}{}",
            if entry.scheme.is_empty() { "http" } else { &entry.scheme },
            entry.verify_path
        ),
                name: entry.name.clone(),
                group: entry.group.clone(),
                contains: entry.verify_contains.clone(),
                ports: p.to_string(),
                timeout: crate::config::DEFAULT_PROBE_TIMEOUT,
                ..Default::default()
            })
        }
        "tcp" => {
            let p = port.unwrap_or(entry.default_port);
            Ok(Service {
                id: sid,
                probe: "tcp".into(),
                target: format!("{host}:{p}"),
                name: entry.name.clone(),
                group: entry.group.clone(),
                ports: p.to_string(),
                timeout: crate::config::DEFAULT_PROBE_TIMEOUT,
                ..Default::default()
            })
        }
        "process" => Ok(Service {
            id: sid,
            probe: "process".into(),
            target: if entry.process_match.is_empty() { entry.id.clone() } else { entry.process_match.clone() },
            name: entry.name.clone(),
            group: entry.group.clone(),
            iface: entry.iface.clone(),
            timeout: crate::config::DEFAULT_PROBE_TIMEOUT,
            ..Default::default()
        }),
        other => Err(ConfigError(format!("{}: probe {other:?} cannot be instantiated from a catalog entry", entry.id))),
    }
}

/// Render a Service as the `[[service]]` block a user would paste into config.toml.
/// Quote a value for a TOML basic string.
///
/// Windows process matches carry a backslash (`win-unpacked\Hermes.exe`), and an unescaped one is an
/// invalid escape sequence: the whole config then fails to parse and the node falls back to defaults.
fn q(v: &str) -> String {
    let mut out = String::with_capacity(v.len() + 2);
    out.push('"');
    for c in v.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn to_toml(service: &Service) -> String {
    let mut lines = vec![
        "[[service]]".to_string(),
        format!("id = {}", q(&service.id)),
        format!("name = {}", q(&service.name)),
        format!("group = {}", q(&service.group)),
        format!("probe = {}", q(&service.probe)),
        format!("target = {}", q(&service.target)),
    ];
    if !service.ports.is_empty() {
        lines.push(format!("ports = {}", q(&service.ports)));
    }
    if !service.contains.is_empty() {
        lines.push(format!("contains = {}", q(&service.contains)));
    }
    if service.max_age_s != 0 {
        lines.push(format!("max_age_s = {}", service.max_age_s));
    }
    if !service.field.is_empty() {
        lines.push(format!("field = {}", q(&service.field)));
    }
    if !service.iface.is_empty() {
        lines.push(format!("iface = {}", q(&service.iface)));
    }
    lines.join("\n")
}

/// Where a fallback on-disk catalog would live, for debugging a custom build.
pub fn default_path() -> PathBuf {
    PathBuf::from("catalog/services.toml")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_os_field_means_everywhere() {
        let e = Entry {
            id: "anywhere".into(),
            name: "Anywhere".into(),
            group: "Test".into(),
            probe: "http".into(),
            default_port: 1,
            verify_path: String::new(),
            verify_contains: String::new(),
            scheme: String::new(),
            process_match: String::new(),
            iface: String::new(),
            notes: String::new(),
            os: Vec::new(),
        };
        // The field was added without a value, not with a default list, so no entry that shipped
        // before this change can disappear from a platform it used to appear on.
        for os in ["linux", "macos", "windows", "freebsd"] {
            assert!(e.runs_on(os), "an untagged entry belongs on {os}");
        }
    }

    #[test]
    fn a_tagged_entry_only_appears_on_its_platforms() {
        let mut e = Entry {
            id: "mac-only".into(),
            name: "Mac Only".into(),
            group: "Test".into(),
            probe: "process".into(),
            default_port: 0,
            verify_path: String::new(),
            verify_contains: String::new(),
            scheme: String::new(),
            process_match: "Hermes.app/Contents/MacOS/Hermes".into(),
            iface: String::new(),
            notes: String::new(),
            os: vec!["macos".into()],
        };
        assert!(e.runs_on("macos"));
        assert!(!e.runs_on("windows"), "a macOS path must not be offered on Windows");
        assert!(!e.runs_on("linux"));

        e.os = vec!["linux".into(), "macos".into()];
        assert!(e.runs_on("linux"));
        assert!(!e.runs_on("windows"));
    }

    #[test]
    fn the_shipped_catalog_offers_something_on_every_platform() {
        let all = load(None).expect("the embedded catalog parses");
        // Every platform we build for must offer something, but the counts are deliberately
        // different: the catalog lists the services this product actually supports on each system,
        // which is a short list on Windows and long on Linux. An untagged entry would leak
        // everywhere, so the floor is low on purpose and the equality is the real check.
        for os in ["linux", "macos", "windows"] {
            let here: Vec<&Entry> = all.iter().filter(|e| e.runs_on(os)).collect();
            assert!(!here.is_empty(), "{os} would be offered nothing at all");
        }
        // The counts are assertions about today's supported list, not targets. Windows legitimately
        // has three entries: the agent, its desktop app and syncthing. Growing the list is a
        // separate job from this test.
        let count = |os: &str| all.iter().filter(|e| e.runs_on(os)).count();
        assert_eq!(count("windows"), 4, "Windows supports hermes, its desktop app, syncthing and portainer today");
        assert!(count("linux") > count("macos"), "Linux runs the most of these");
        // And the tags must be doing something: the macOS-only entries are genuinely absent elsewhere.
        let win: Vec<&Entry> = all.iter().filter(|e| e.runs_on("windows")).collect();
        assert!(
            !win.iter().any(|e| e.id == "hermes-desktop"),
            "the macOS .app path must not be offered on Windows"
        );
    }

    #[test]
    fn every_http_entry_carries_a_signature() {
        // The invariant that makes discovery trustworthy. Before this was enforced, 16 of 50 entries
        // shipped with an empty signature and port 5000 (macOS AirPlay) was reported as Frigate.
        let entries = load(None).expect("embedded catalog must parse");
        let unsigned: Vec<&str> = entries
            .iter()
            .filter(|e| e.is_http() && !e.has_signature())
            .map(|e| e.id.as_str())
            .collect();
        assert!(unsigned.is_empty(), "http entries without a signature: {unsigned:?}");
    }

    #[test]
    fn an_unsigned_http_entry_is_refused_at_load() {
        let bad = r#"
[[catalog]]
id = "frigate"
name = "Frigate"
group = "Cameras"
probe = "http"
default_port = 5000
verify_path = "/api/version"
verify_contains = ""
"#;
        let err = parse(bad, "<test>").unwrap_err().to_string();
        assert!(err.contains("verify_contains"), "got: {err}");
    }

    #[test]
    fn the_shipped_catalog_is_the_arena_not_a_speculation() {
        // Deliberately small. A private script or a project only this machine runs does not belong
        // here; neither does software nobody in the fleet has installed.
        let entries = load(None).unwrap();
        assert!(!entries.is_empty(), "catalog must not be empty");
        // 43 after the eleven this machine runs, the control server and the indexer. The ceiling moves when the fleet grows, not when a
        // list looks short: the point is that nothing was added speculatively.
        assert!(entries.len() <= 45, "catalog drifted back into speculation: {}", entries.len());
        let ids: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        for expected in ["9router", "syncthing", "v2raya", "ntfy", "vocechat", "searxng", "vaultwarden", "docker", "ssh", "headscale", "prowlarr"] {
            assert!(ids.contains(&expected), "fleet service {expected} is missing from the catalog");
        }
        // Absence is a feature: these were all speculative. Jellyfin used to be on this list, and
        // left it the day it was installed on the Miix. That is the only reason a name comes off.
        for gone in ["grafana", "prometheus", "postgres", "frigate"] {
            assert!(!ids.contains(&gone), "{gone} is not run anywhere and should not be catalogued");
        }
    }

    

    #[test]
    fn instantiate_builds_expected_targets() {
        let entries = load(None).unwrap();
        let e = by_id(&entries, "syncthing").expect("syncthing entry");
        let svc = instantiate(e, "127.0.0.1", None, "").unwrap();
        assert!(svc.target.starts_with("http://127.0.0.1:8384"), "got {}", svc.target);
        assert!(svc.timeout > 0.0, "an instantiated service must carry a real timeout, got {}", svc.timeout);

        let svc2 = instantiate(e, "10.0.0.5", Some(9999), "2").unwrap();
        assert_eq!(svc2.id, "syncthing-2");
        assert!(svc2.target.contains(":9999"));
        assert_eq!(svc2.ports, "9999");
    }

    #[test]
    fn a_windows_path_survives_the_written_block() {
        // An unescaped backslash is an invalid TOML escape, so the whole config failed to parse and
        // the node silently fell back to defaults.
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("c.toml");
        let svc = Service {
            id: "hermes-desktop-win".into(),
            name: "Hermes Desktop".into(),
            group: "Agents".into(),
            probe: "process".into(),
            target: "win-unpacked\\Hermes.exe".into(),
            ..Default::default()
        };
        std::fs::write(&f, to_toml(&svc)).unwrap();
        let cfg = crate::config::load(Some(&f)).expect("the block parses");
        let got = cfg.services.iter().find(|s| s.id == "hermes-desktop-win").unwrap();
        assert_eq!(got.target, "win-unpacked\\Hermes.exe");
    }

    #[test]
    fn to_toml_round_trips_through_the_config_parser() {
        let entries = load(None).unwrap();
        let e = by_id(&entries, "nginx").unwrap();
        let svc = instantiate(e, "127.0.0.1", None, "").unwrap();
        let block = to_toml(&svc);
        let parsed: toml::Table = block.parse().expect("generated block must be valid TOML");
        let service = parsed.get("service").and_then(|v| v.as_array()).and_then(|a| a.first());
        assert!(service.is_some(), "generated block did not produce a [[service]] row");
    }

    #[test]
    fn duplicate_ids_are_rejected() {
        let bad = "[[catalog]]\nid=\"a\"\nprobe=\"http\"\ndefault_port=1\n[[catalog]]\nid=\"a\"\nprobe=\"http\"\ndefault_port=2\n";
        assert!(parse(bad, "test").is_err());
    }

    #[test]
    fn http_entry_needs_a_port() {
        let bad = "[[catalog]]\nid=\"a\"\nprobe=\"http\"\n";
        assert!(parse(bad, "test").is_err());
    }
}
