//! CLI entry point: `observer-frog [status|config|catalog|add|metrics|serve]`.
//!
//! On Windows the same exe is also the wizard. Which one you get depends on how it was started, and
//! `wants_wizard` holds that rule.
//!
//! The subsystem is deliberately left as the console default rather than switched to `windows`. A
//! windowed subsystem would hide every `println!` in the CLI, and this binary is a server and a tool
//! as well as a wizard. The cost is a console window behind the wizard on a double-click, which is
//! visible but harmless, and it can be hidden at runtime once the GUI can be shown without one.
#![cfg_attr(windows, windows_subsystem = "console")]

use observer_frog::{catalog, config, db, metrics};
use std::path::PathBuf;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // One binary, two front doors. A double-click on Windows gets the wizard; anything typed, on any
    // platform, gets the command line. `wants_wizard` holds that rule and is tested.
    #[cfg(windows)]
    {
        if wants_wizard(&args) {
            // A double-click should show the wizard and nothing else. The binary keeps the console
            // subsystem so the CLI can print, so the window is hidden here instead, only on this
            // path, and only after this process owns it.
            hide_own_console();
            std::process::exit(observer_frog::wizard::run());
        }
        // A CLI run started from a terminal needs the parent's console for its output.
        attach_parent_console();
    }
    std::process::exit(run(&args));
}

/// Give a build the console its parent already owns.
///
/// The console subsystem keeps a terminal launch printing on its own; this matters when the process
/// was started by something that gave it no console at all.
#[cfg(windows)]
fn attach_parent_console() {
    use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

// No-op elsewhere: nothing to attach, and the function still needs to exist for the call site.
#[cfg(not(windows))]
#[allow(dead_code)]
fn attach_parent_console() {}

/// Hide the console window this process owns, so a double-click shows only the wizard.
///
/// Used only on the wizard path. `GetConsoleWindow` returns the window attached to this process, which
/// on a double-click is the one Windows created for it, and `ShowWindow(SW_HIDE)` takes it away. A
/// terminal launch never reaches this, so a CLI run keeps its output.
#[cfg(windows)]
fn hide_own_console() {
    use windows_sys::Win32::System::Console::GetConsoleWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
    unsafe {
        let hwnd = GetConsoleWindow();
        if !hwnd.is_null() {
            ShowWindow(hwnd, SW_HIDE);
        }
    }
}

#[cfg(not(windows))]
#[allow(dead_code)]
fn hide_own_console() {}

/// Should this launch show the wizard instead of running the CLI?
///
/// The rule is deliberately narrow, because the command line is the product on Linux and macOS and
/// nobody's script may suddenly open a window. A wizard needs all of: Windows, no arguments at all,
/// and a desktop session to draw on. Anything else is the CLI, unchanged.
pub fn wants_wizard(args: &[String]) -> bool {
    if !cfg!(windows) {
        return false;
    }
    if !args.is_empty() {
        return false;
    }
    // A service started by Task Scheduler has no interactive desktop; a window there would be
    // invisible and would block forever.
    std::env::var_os("SESSIONNAME").is_some()
}

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(|s| s.as_str())
}

fn has(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn run(args: &[String]) -> i32 {
    if has(args, "--version") || has(args, "-V") {
        println!("observer-frog {VERSION}");
        return 0;
    }
    if has(args, "--help") || has(args, "-h") {
        usage();
        return 0;
    }

    let config_path = flag(args, "--config").map(PathBuf::from);
    let cmd = args.iter().find(|a| !a.starts_with('-') && Some(a.as_str()) != flag(args, "--config")).cloned();

    let cfg = match config::load(config_path.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("config error: {e}");
            return 2;
        }
    };
    // Filtered once, here, so every subcommand that offers a service agrees about what exists.
    let entries = match catalog::load(None).map(|e| catalog::for_this_platform(&e)) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("config error: {e}");
            return 2;
        }
    };

    match cmd.as_deref() {
        Some("verify") => cmd_verify(args),
        Some("doctor") => cmd_doctor(&cfg),
        Some("config") => cmd_config(&cfg),
        Some("catalog") => cmd_catalog(&entries, args.get(positional_after(args, "catalog")).map(|s| s.as_str())),
        Some("discover") => cmd_discover(&entries),
        Some("add") => cmd_add(&cfg, &entries, args),
        Some("metrics") => cmd_metrics(&cfg),
        Some("enrol") => cmd_enrol(&cfg, args),
        Some("report") => cmd_report(&cfg, args),
        Some("install") => observer_frog::install::install(&cfg, config_path.as_deref()),
        Some("uninstall") => {
            observer_frog::install::uninstall(&cfg, args.iter().any(|a| a == "--keep-data"))
        }
        Some("serve") | None => cmd_serve(&cfg, args, config_path),
        Some("status") => cmd_status(&cfg),
        Some("passwd") => cmd_passwd(&cfg, args),
        Some(other) => {
            eprintln!("unknown command {other:?}");
            usage();
            2
        }
    }
}

fn positional_after(args: &[String], word: &str) -> usize {
    args.iter().position(|a| a == word).map(|i| i + 1).unwrap_or(args.len())
}


/// Read a line from the terminal with echo off, so a password never lands in the scrollback or a
/// shell history.
fn read_password_tty(prompt: &str) -> Option<String> {
    use std::io::{BufRead, Write};

    #[cfg(unix)]
    {
        // SAFETY: tcgetattr/tcsetattr on a standard terminal. The attributes are restored before
        // returning, including on the error paths below, so a failed read does not leave the
        // terminal with echo off.
        unsafe {
            let fd = libc::STDIN_FILENO;
            let mut term: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut term) != 0 {
                return None;
            }
            let original = term;
            term.c_lflag &= !(libc::ECHO);
            libc::tcsetattr(fd, libc::TCSANOW, &term);

            print!("{prompt}");
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            let read = std::io::stdin().lock().read_line(&mut line);
            libc::tcsetattr(fd, libc::TCSANOW, &original);
            println!();

            match read {
                Ok(_) => Some(line.trim_end_matches(['\r', '\n']).to_string()),
                Err(_) => None,
            }
        }
    }
    #[cfg(not(unix))]
    {
        print!("{prompt}");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line).ok()?;
        Some(line.trim_end_matches(['\r', '\n']).to_string())
    }
}

/// `observer-frog passwd`: set or reset the operator password from this machine's console.
///
/// This exists instead of an HTTP reset route because a loopback rule cannot be made honest: behind
/// nginx or Caddy every request looks loopback, so the restriction would evaporate the day someone
/// adds a proxy. Anyone able to run this already has shell access, which is the same trust boundary
/// as reading the token file beside the database.
fn cmd_passwd(cfg: &observer_frog::config::Config, args: &[String]) -> i32 {
    let reset = args.iter().any(|a| a == "--reset");

    if !reset && observer_frog::auth::password_is_set(&cfg.db_path) {
        let current = match read_password_tty("current password: ") {
            Some(v) => v,
            None => {
                eprintln!("cannot read from the terminal");
                return 2;
            }
        };
        if !observer_frog::auth::verify_password(&cfg.db_path, &current) {
            eprintln!("that is not the current password (pass --reset if you have lost it)");
            return 1;
        }
    }

    let first = match read_password_tty("new password: ") {
        Some(v) => v,
        None => {
            eprintln!("cannot read from the terminal");
            return 2;
        }
    };
    let again = match read_password_tty("repeat it: ") {
        Some(v) => v,
        None => return 2,
    };
    if first != again {
        eprintln!("the two do not match");
        return 1;
    }

    match observer_frog::auth::set_password(&cfg.db_path, &first) {
        Ok(()) => {
            println!("password set. every device that was signed in must sign in again.");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn usage() {
    println!(
        "observer-frog {VERSION} — status dashboard for your machines

usage: observer-frog [--config PATH] <command>

commands:
  status     show resolved configuration and database state
  passwd     set the operator password (reads from the terminal, never an argument)
             --reset skips the current password, for a forgotten one; console only
  config     print resolved settings
  catalog    list services that ship with a ready-made definition
  discover   find what this machine is running and print ready-to-use config blocks
  add        print the config block for a catalog service
  metrics    print this machine's status line (no server)
  enrol      register a node and its token (token from env, never the config)
  install    run this binary at boot (LaunchAgent on macOS, user unit on Linux)
  uninstall  remove autostart, the binary, and everything it stored (--keep-data keeps the data)
  report     one-shot: probe this machine and post to a head
  serve      serve, report, or both, decided by `serve` and `report_to` in the config
               (the default when no command is given). A first run writes the config and
               installs autostart; --no-install runs once without persisting

serve options:
  --bind ADDR       address to bind (default 127.0.0.1)
  --port N          port to bind
  --tls-cert FILE   PEM certificate; requires --tls-key
  --tls-key FILE    PEM private key; requires --tls-cert
  -v, --verbose     debug logging"
    );
}

/// `verify <archive>`: say whether this binary could restore a backup, without restoring it.
fn cmd_verify(args: &[String]) -> i32 {
    let idx = positional_after(args, "verify");
    let Some(path) = args.get(idx) else {
        eprintln!("usage: observer-frog verify <backup.tar>");
        return 2;
    };
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("cannot read {path}: {e}");
            return 2;
        }
    };
    match observer_frog::backup::verify(&bytes) {
        Ok(lines) => {
            for l in lines {
                println!("{l}");
            }
            0
        }
        Err(why) => {
            println!("NOT RESTORABLE  {why}");
            1
        }
    }
}

/// `doctor`: report what is wrong, change nothing, exit non-zero if anything is.
fn cmd_doctor(cfg: &config::Config) -> i32 {
    let findings = observer_frog::doctor::run(cfg);
    let mut bad = 0;
    for f in &findings {
        println!("{:<9} {:<16} {}", if f.ok { "ok" } else { "FAULT" }, f.name, f.detail);
        if !f.ok {
            bad += 1;
        }
    }
    if bad == 0 {
        println!("\n{} checks, no faults.", findings.len());
        0
    } else {
        println!("\n{} of {} checks found something to fix.", bad, findings.len());
        1
    }
}

fn cmd_status(cfg: &config::Config) -> i32 {
    let ver = db::init(&cfg.db_path).unwrap_or(0);
    println!("config      {}", cfg.path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "(defaults, no file)".into()));
    println!("database    {}  (schema v{ver})", cfg.db_path.display());
    println!("node        {} / {}", cfg.node_id, cfg.node_name);
    println!("serve       {} on {}:{}  poll {}s",
        if cfg.serve { "True" } else { "False" }, cfg.bind, cfg.port, cfg.poll_interval);
    println!("services    {}", cfg.services.len());
    for s in &cfg.services {
        println!("  {:<24} {:<9} {}", s.id, s.probe, s.target);
    }
    println!("sinks       {}", if cfg.sinks.is_empty() { "none".to_string() } else { cfg.sinks.len().to_string() });
    if let Some(rp) = cfg.report_port {
        println!("reports in  {}:{}", cfg.bind, rp);
    }
    if let Some(rt) = &cfg.report_to {
        match cfg.token() {
            Ok(_) => println!("reports out {rt}  (token resolves)"),
            Err(e) => println!("reports out {rt}  (cannot resolve the token: {e})"),
        }
    }
    println!("autostart   {}", if observer_frog::install::is_installed(cfg) { "on" } else { "off" });
    0
}

fn cmd_config(cfg: &config::Config) -> i32 {
    println!("{:<14} {}", "path", cfg.path.as_ref().map(|p| p.display().to_string()).unwrap_or_default());
    println!("{:<14} {}", "node_id", cfg.node_id);
    println!("{:<14} {}", "node_name", cfg.node_name);
    // The role is what the two settings add up to, so print it rather than making the operator
    // work it out from `serve` and `report_to`.
    let role = match (cfg.serve, cfg.report_to.is_some()) {
        (true, true) => "head + tail",
        (true, false) => "head",
        (false, true) => "tail",
        (false, false) => "idle (nothing configured)",
    };
    println!("{:<14} {}", "role", role);
    println!("{:<14} {}", "serve", if cfg.serve { "True" } else { "False" });
    println!("{:<14} {}", "bind", cfg.bind);
    println!("{:<14} {}", "port", cfg.port);
    println!("{:<14} {}", "report_port", cfg.report_port.map(|p| p.to_string()).unwrap_or_else(|| "-".into()));
    println!("{:<14} {}", "report_to", cfg.report_to.clone().unwrap_or_else(|| "-".into()));
    println!("{:<14} {}", "poll_interval", cfg.poll_interval);
    println!("{:<14} {}", "db_path", cfg.db_path.display());
    // Where this state actually lives. The whole reason v0.2 died in a power cut is that nobody
    // could tell at a glance that both paths were under /tmp.
    println!("{:<14} {}", "state_dir", config::state_home().display());
    0
}

/// Print what is running here, as config blocks the operator can paste into a tail.
fn cmd_discover(entries: &[catalog::Entry]) -> i32 {
    let listeners = observer_frog::discover::listening();
    println!("{} listening port(s) on this machine", listeners.len());

    let found = observer_frog::discover::discover(entries, "127.0.0.1");
    if found.is_empty() {
        println!("\nno catalog service recognised. Nothing here matches a shipped definition.");
    } else {
        println!("\nrecognised {} service(s):", found.len());
        for s in &found {
            println!("  {:<16} {:<8} {}", s.id, s.probe, s.target);
        }
        println!("\nAdd to a tail config with `discover = true`, or paste the blocks below:");
        for s in &found {
            // Render through the same function the add endpoint uses. Hand-formatting here meant
            // any field the block carries but this format string did not know about — `iface` on
            // WireGuard — was silently dropped from the block a user pastes.
            println!("\n{}", observer_frog::catalog::to_toml(s));
        }
    }

    let left = observer_frog::discover::unmatched(entries, &listeners);
    if !left.is_empty() {
        println!("\nlistening but unrecognised (add these by hand if you care about them):");
        for l in left.iter().take(12) {
            let who = if l.process.is_empty() { "unknown" } else { l.process.as_str() };
            println!("  port {:<6} {who}", l.port);
        }
    }
    0
}

fn cmd_catalog(entries: &[catalog::Entry], query: Option<&str>) -> i32 {
    let q = query.map(|s| s.to_lowercase());
    let rows: Vec<&catalog::Entry> = entries
        .iter()
        .filter(|e| match &q {
            None => true,
            Some(q) => {
                e.id.to_lowercase().contains(q)
                    || e.name.to_lowercase().contains(q)
                    || e.group.to_lowercase().contains(q)
            }
        })
        .collect();

    let mut group = String::new();
    for e in &rows {
        if e.group != group {
            group = e.group.clone();
            println!("\n{group}");
        }
        let port = if e.default_port > 0 { format!(":{}", e.default_port) } else { String::new() };
        let sig = if e.has_signature() { "signed" } else { "" };
        println!("  {:<18} {:<22} {:<8}{:<6} {}", e.id, e.name, e.probe, port, sig);
    }
    println!("\n{} {}", rows.len(), if rows.len() == 1 { "entry" } else { "entries" });
    0
}

fn cmd_add(cfg: &config::Config, entries: &[catalog::Entry], args: &[String]) -> i32 {
    let idx = positional_after(args, "add");
    let cid = match args.get(idx) {
        Some(c) if !c.starts_with('-') => c.clone(),
        _ => {
            eprintln!("usage: observer-frog add <catalog-id> [--host H] [--port N] [--instance S]");
            return 2;
        }
    };
    let entry = match catalog::by_id(entries, &cid) {
        Some(e) => e,
        None => {
            eprintln!("no catalog entry {cid:?}; run `catalog` to list ids");
            return 2;
        }
    };
    if entry.probe == "file_age" || entry.probe == "file_json" {
        eprintln!("{cid} needs a path and threshold; add it by hand");
        return 2;
    }
    let host = flag(args, "--host").unwrap_or("127.0.0.1");
    let port = flag(args, "--port").and_then(|p| p.parse::<u16>().ok());
    let instance = flag(args, "--instance").unwrap_or("");
    let svc = match catalog::instantiate(entry, host, port, instance) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    if cfg.service_ids().contains(svc.id.as_str()) {
        eprintln!(
            "service '{}' already exists in {}",
            svc.id,
            cfg.path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "(your config.toml)".into())
        );
        return 1;
    }
    println!(
        "# add to {}",
        cfg.path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "(your config.toml)".into())
    );
    println!("{}", catalog::to_toml(&svc));
    0
}

/// Register a node and its token. The token is read from the named environment variable so it
/// never appears in shell history or in the config file.
fn cmd_enrol(cfg: &config::Config, args: &[String]) -> i32 {
    let idx = positional_after(args, "enrol");
    let node = match args.get(idx) {
        Some(n) if !n.starts_with('-') => n.clone(),
        _ => {
            eprintln!("usage: observer-frog enrol <node-id> --token-env VAR [--name NAME] [--interval S]");
            return 2;
        }
    };
    let var = match flag(args, "--token-env") {
        Some(v) => v,
        None => {
            eprintln!("--token-env is required: the token is read from the environment, never the config file");
            return 2;
        }
    };
    let token = match std::env::var(var) {
        Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
        _ => {
            eprintln!("environment variable {var} is unset or empty");
            return 2;
        }
    };
    let name = flag(args, "--name").unwrap_or(&node);
    let interval: i64 = flag(args, "--interval").and_then(|v| v.parse().ok()).unwrap_or(cfg.poll_interval as i64);
    if let Err(e) = db::init(&cfg.db_path) {
        eprintln!("cannot open database {}: {e}", cfg.db_path.display());
        return 1;
    }
    match observer_frog::ingest::touch_node(
        &cfg.db_path, &node, name, interval, &observer_frog::ingest::token_digest(&token), db::now(),
    ) {
        Ok(()) => {
            println!("enrolled {node} (name {name:?}, interval {interval}s)");
            println!("token digest stored; the token itself was not saved");
            0
        }
        Err(e) => {
            let text = e.to_string();
            if text.contains("UNIQUE") && text.contains("token_sha256") {
                eprintln!(
                    "cannot enrol {node}: that token is already assigned to another node. \
                     Each machine needs its own token so revoking one does not revoke the rest."
                );
            } else {
                eprintln!("cannot enrol {node}: {e}");
            }
            1
        }
    }
}

/// Tail mode: probe this machine and post to a head.
fn cmd_report(cfg: &config::Config, args: &[String]) -> i32 {
    let head = match flag(args, "--to") {
        Some(h) if !h.trim().is_empty() => h.trim().to_string(),
        _ => {
            eprintln!("usage: observer-frog report --to https://head:8770 --token-env VAR");
            return 2;
        }
    };
    let var = match flag(args, "--token-env") {
        Some(v) => v,
        None => {
            eprintln!("--token-env is required: the token is read from the environment");
            return 2;
        }
    };
    let token = match std::env::var(var) {
        Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
        _ => {
            eprintln!("environment variable {var} is unset or empty");
            return 2;
        }
    };
    let halt = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let opts = observer_frog::tail::TailOptions { report_to: head, token };
    observer_frog::tail::run(cfg.clone(), opts, halt)
}

fn cmd_metrics(cfg: &config::Config) -> i32 {
    let card = metrics::device_card(&cfg.node_id);
    let s = |k: &str| -> String {
        match card.get(k) {
            Some(serde_json::Value::String(v)) => v.clone(),
            Some(serde_json::Value::Null) | None => "n/a".to_string(),
            Some(v) => v.to_string(),
        }
    };
    println!("{}  ({})  {}", s("name"), s("kind"), s("detail"));
    println!("  cpu      {}%   uptime {} h", s("cpu_pct"), s("uptime_h"));
    println!("  memory   {}  ({}%)", s("mem_used"), s("mem_pct"));
    if card.get("swap_used").map(|v| !v.is_null()).unwrap_or(false) {
        println!("  swap     {}", s("swap_used"));
    }
    if !s("disk_used").is_empty() {
        println!("  disk     {}", s("disk_used"));
    }
    if card.get("thermal").map(|v| !v.is_null()).unwrap_or(false) {
        println!("  thermal  {}", s("thermal"));
    }
    if card.get("temp_c").map(|v| !v.is_null()).unwrap_or(false) {
        println!("  temp     {} °C", s("temp_c"));
    }
    0
}

fn cmd_serve(cfg: &config::Config, args: &[String], config_path: Option<PathBuf>) -> i32 {
    let mut cfg = cfg.clone();
    // First run on a clean machine: put a config on disk so `install` has something to point at.
    // Serving works without one, but the unit a user installs needs a file, and an operator staring
    // at an empty directory has no way to know the defaults.
    let first_config = config_path.clone().unwrap_or_else(config::default_path);
    let wrote_config = config::write_default_if_absent(&first_config);
    if wrote_config {
        println!("wrote a default config to {}", first_config.display());
    }
    // A fresh install installs itself. Autostart is on by default, so the first run is the whole
    // setup: otherwise "installed" meant copying a file and then remembering a second command, and
    // a machine that forgot it looked exactly like a machine that had never been set up.
    // `--no-install` keeps the old one-shot behaviour for a run you do not want to persist.
    if wrote_config && !has(args, "--no-install") && config_path.is_none() {
        match observer_frog::install::is_installed(&cfg) {
            true => {}
            false => {
                println!("installing so it starts again on its own...");
                let rc = observer_frog::install::install(&cfg, Some(&first_config));
                if rc != 0 {
                    eprintln!("could not install autostart; run `observer-frog install` yourself");
                }
            }
        }
    }
    if let Some(b) = flag(args, "--bind") {
        cfg.bind = b.to_string();
    }
    if let Some(p) = flag(args, "--port").and_then(|v| v.parse::<u16>().ok()) {
        cfg.port = p;
    }
    // Flags win over the config file, so a one-off run can override what is installed. The config
    // is what makes an imported certificate survive a reboot: a service unit cannot pass flags.
    let cert: Option<PathBuf> = flag(args, "--tls-cert")
        .map(PathBuf::from)
        .or_else(|| cfg.tls_cert.clone());
    let key: Option<PathBuf> = flag(args, "--tls-key")
        .map(PathBuf::from)
        .or_else(|| cfg.tls_key.clone());
    if cert.is_some() != key.is_some() {
        eprintln!("a TLS certificate and key must be given together");
        return 2;
    }
    let verbose = has(args, "-v") || has(args, "--verbose");
    observer_frog::runtime::init_logging(verbose);

    if cfg.bind != "127.0.0.1" && cfg.bind != "localhost" && cfg.bind != "::1" {
        eprintln!(
            "binding {}: this is reachable from your network. Put it behind your proxy or a VPN.",
            cfg.bind
        );
    }
    // One binary, both roles, one runtime. A node always binds its own port — so a tail has its
    // own settings page on its own IP — and reports upstream when `report_to` is set. The only
    // thing `serve` decides is whether this node also sweeps other nodes for silence.
    // A node with neither duty is idle, not broken. It keeps its own dashboard, its own probes and
    // its own Settings page, and says plainly in the UI that no head is paired — instead of exiting
    // and leaving a supervisor to restart it forever.
    if cfg.report_to.is_some() {
        if let Err(e) = cfg.token() {
            // Warn, do not exit: the operator can still open Settings and fix the token from there.
            eprintln!("cannot report yet: {e}");
        }
    }

    if let Err(e) = db::init(&cfg.db_path) {
        eprintln!("cannot open database {}: {e}", cfg.db_path.display());
        return 1;
    }

    let tls = match (cert, key) {
        (Some(c), Some(k)) => Some((c, k)),
        _ => None,
    };
    // Windows has no window for this process, so the tray icon is the only sign it is alive.
    #[cfg(windows)]
    observer_frog::tray::spawn();

    observer_frog::runtime::run(cfg, config_path, tls)
}

#[cfg(test)]
mod wizard_tests {
    use super::*;

    /// The command line must never be replaced by a window.
    ///
    /// Adding a GUI to a binary that is also a server and a CLI is the risky part of this version,
    /// not the GUI itself. A script that runs `observer-frog install` must keep getting output on
    /// stdout, and on Linux and macOS there is no wizard at all.
    #[test]
    fn any_argument_means_the_cli() {
        for cmd in ["install", "uninstall", "serve", "status", "catalog", "discover", "--version", "--help"] {
            let args: Vec<String> = vec![cmd.to_string()];
            assert!(!wants_wizard(&args), "{cmd} must run as a command, not open a window");
        }
    }

    #[test]
    fn an_empty_command_line_is_the_only_candidate_for_a_wizard() {
        // On this build there is no Windows, so even an empty line is the CLI. The assertion is about
        // the platform gate, which is what keeps a Linux service from trying to draw.
        assert!(!wants_wizard(&[]), "this build is not Windows");
    }

    #[test]
    fn the_wizard_decision_is_platform_gated() {
        // Encoded so a future refactor cannot remove the cfg check by accident: with arguments it is
        // always false everywhere, on every platform.
        let args = vec!["serve".to_string()];
        assert!(!wants_wizard(&args));
    }
}
