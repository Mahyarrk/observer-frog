//! `observer-frog doctor`: answer the questions that otherwise cost an afternoon.
//!
//! Every check here exists because answering it by hand was slow, and slow in a way a person who did
//! not write this program cannot get past. The one that matters most is which *process* owns the
//! dashboard port: a stale binary serving an old build answers every request identically to a correct
//! one, and the only way to tell them apart is to look at the pid and its file.
//!
//! Read-only by design. It reports; it never repairs. A diagnostic that changes things cannot be run
//! on a machine someone is trying to understand.

use crate::config::Config;

/// One finding. `ok` false means the check found something the operator should act on.
pub struct Finding {
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
}

impl Finding {
    fn pass(name: &'static str, detail: impl Into<String>) -> Self {
        Self { name, ok: true, detail: detail.into() }
    }
    fn fail(name: &'static str, detail: impl Into<String>) -> Self {
        Self { name, ok: false, detail: detail.into() }
    }
}

/// Run every check. The order is the order a person would ask them, not the order they are cheapest.
pub fn run(cfg: &Config) -> Vec<Finding> {
    let mut out = Vec::new();
    out.push(check_config(cfg));
    out.push(check_role(cfg));
    out.push(check_dashboard_port(cfg));
    out.push(check_report_port(cfg));
    out.push(check_unit(cfg));
    out.push(check_database(cfg));
    out.push(check_clock());
    out.push(check_certificate(cfg));
    out
}

fn check_config(cfg: &Config) -> Finding {
    match cfg.path.as_ref() {
        Some(p) if p.exists() => Finding::pass("config", format!("{} parses", p.display())),
        Some(p) => Finding::fail("config", format!("{} does not exist", p.display())),
        None => Finding::pass("config", "no file; built-in defaults"),
    }
}

fn check_role(cfg: &Config) -> Finding {
    let role = match (cfg.serve, cfg.report_to.is_some()) {
        (true, false) => "head: serves, reports nowhere",
        (false, true) => "tail: reports to a head",
        (true, true) => "both: serves and reports",
        (false, false) => "idle: neither serving nor reporting",
    };
    // Idle is legal and the UI explains it, so it is not a failure. It is worth naming loudly.
    Finding::pass("role", role)
}

/// Who owns the dashboard port, and where that process's binary came from.
///
/// This is the check the whole command exists for. "The dashboard shows the old version" is
/// indistinguishable from "the dashboard is correct" until you know which file is running.
fn check_dashboard_port(cfg: &Config) -> Finding {
    if !cfg.serve {
        return Finding::pass("dashboard port", format!("{} not bound: this node does not serve", cfg.port));
    }
    match crate::lan::listener_owner(cfg.port) {
        Some(pid) => {
            let exe = process_exe(pid).unwrap_or_else(|| "(unknown)".into());
            Finding::pass(
                "dashboard port",
                format!("{}:{cfg_port} is held by pid {pid} ({exe})", cfg.bind, cfg_port = cfg.port),
            )
        }
        None => Finding::fail(
            "dashboard port",
            format!(
                "{}:{} is not listening, but this node is configured to serve",
                cfg.bind, cfg.port
            ),
        ),
    }
}

fn check_report_port(cfg: &Config) -> Finding {
    // A report port only exists to receive reports, and only a serving node accepts them. A tail
    // that still carries the key from an older config is not faulty: the listener is gated on
    // `serve`, so nothing is expected to be bound and saying so would be a false alarm on every
    // tail that was ever a head.
    if !cfg.serve {
        return Finding::pass("report port", "off: this node does not serve, so it accepts no reports");
    }
    let Some(rp) = cfg.report_port else {
        // A head with no report port is the fault that made heads invisible to discovery once
        // already.
        return Finding::fail(
            "report port",
            "no report_port, so this head cannot be discovered by other machines (set report_port = 0 to mean \"none\" deliberately)",
        );
    };
    if rp == 0 {
        return Finding::pass("report port", "explicitly disabled");
    }
    match crate::lan::listener_owner(rp) {
        Some(pid) => Finding::pass("report port", format!("{}:{rp} is held by pid {pid}", cfg.bind)),
        None => Finding::fail(
            "report port",
            format!("{}:{rp} is not listening, so no machine can report here", cfg.bind),
        ),
    }
}

fn check_unit(cfg: &Config) -> Finding {
    if !crate::install::is_installed(cfg) {
        return Finding::pass("autostart", "not installed; running from a shell");
    }
    match crate::install::unit_state() {
        Some(state) if state == "running" => Finding::pass("autostart", "the unit is installed and running"),
        Some(state) => Finding::fail("autostart", format!("the unit is installed but {state}")),
        None => Finding::fail("autostart", "the unit is installed but its state cannot be read"),
    }
}

fn check_database(cfg: &Config) -> Finding {
    let path = &cfg.db_path;
    match std::fs::metadata(path) {
        Ok(m) => {
            let mb = m.len() as f64 / (1024.0 * 1024.0);
            // A database that has grown past a few hundred MB is not an error, it is a fact worth
            // seeing before it becomes one.
            if mb > 512.0 {
                Finding::fail("database", format!("{} is {mb:.0} MB", path.display()))
            } else {
                Finding::pass("database", format!("{} is {mb:.1} MB", path.display()))
            }
        }
        Err(_) => Finding::pass("database", format!("{} does not exist yet", path.display())),
    }
}

/// A clock far from real time breaks TLS silently and makes alert stamps lie.
fn check_clock() -> Finding {
    let now = crate::db::now();
    // Anything before this is a clock that never got set — 2024-01-01. A machine that thinks it is
    // 1970 will hand out sessions that are already expired and certificates that are not yet valid.
    const SANE_FLOOR: i64 = 1_704_067_200;
    if now < SANE_FLOOR {
        Finding::fail("clock", format!("system time reads {now}, which is before 2024"))
    } else {
        Finding::pass("clock", format!("system time is {}", crate::notify::stamp_of(now)))
    }
}

fn check_certificate(cfg: &Config) -> Finding {
    let Some(cert) = cfg.tls_cert.as_ref() else {
        return Finding::pass("certificate", "no TLS certificate: plain HTTP only");
    };
    if !cert.exists() {
        return Finding::fail("certificate", format!("{} is configured but missing", cert.display()));
    }
    match crate::db::cert_days(&cfg.db_path, "__head__", 0) {
        Some(d) if d < 0 => Finding::fail("certificate", format!("expired {} day(s) ago", -d)),
        Some(d) => Finding::pass("certificate", format!("expires in {d} day(s)")),
        None => Finding::pass("certificate", format!("{} is present", cert.display())),
    }
}

/// The executable behind a pid, so a stale binary can be named.
fn process_exe(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        return std::fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .map(|p| p.display().to_string());
    }
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("ps")
            .args(["-o", "comm=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return (!s.is_empty()).then_some(s);
    }
    #[cfg(windows)]
    {
        let out = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!("(Get-Process -Id {pid}).Path"),
            ])
            .output()
            .ok()?;
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return (!s.is_empty()).then_some(s);
    }
    #[allow(unreachable_code)]
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_head_with_no_report_port_is_reported_as_a_fault() {
        let mut cfg = Config::default();
        cfg.serve = true;
        cfg.report_port = None;
        let f = check_report_port(&cfg);
        assert!(!f.ok, "a head nobody can discover must not pass silently");
        assert!(f.detail.contains("report_port"), "{}", f.detail);
    }

    #[test]
    fn a_tail_with_no_report_port_is_fine() {
        let mut cfg = Config::default();
        cfg.serve = false;
        cfg.report_port = None;
        assert!(check_report_port(&cfg).ok);
    }

    #[test]
    fn a_not_serving_node_does_not_complain_about_its_dashboard_port() {
        let mut cfg = Config::default();
        cfg.serve = false;
        let f = check_dashboard_port(&cfg);
        assert!(f.ok);
        assert!(f.detail.contains("not bound"), "{}", f.detail);
    }

    #[test]
    fn an_idle_node_is_described_rather_than_failed() {
        let mut cfg = Config::default();
        cfg.serve = false;
        cfg.report_to = None;
        let f = check_role(&cfg);
        assert!(f.ok, "idle is a legal state");
        assert!(f.detail.contains("idle"), "{}", f.detail);
    }

    #[test]
    fn every_check_returns_a_name_and_a_detail() {
        let cfg = Config::default();
        let findings = run(&cfg);
        assert_eq!(findings.len(), 8);
        for f in findings {
            assert!(!f.name.is_empty());
            assert!(!f.detail.is_empty(), "{} has no detail", f.name);
        }
    }
}
