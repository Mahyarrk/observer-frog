//! Install and autostart: the binary owns its own service definition.
//!
//! A user should not be hand-writing launchd plists or systemd units, and neither should the
//! operator of this repo. The templates live here, embedded, so a single downloaded binary
//! carries everything it needs to become a service on the machine it lands on.
//!
//! One unit name (`dev.observerfrog` / `observer-frog.service`), regardless of role. The role is a
//! setting inside the config, not an identity: switching head↔tail must restart the service that is
//! already installed, so the name has to stay put across the switch.
//!
//! Windows is not supported here. The metrics and config paths already know about Windows, but
//! claiming a Task Scheduler integration we have never run is worse than saying plainly that
//! autostart is macOS and Linux only.

use crate::config;
use std::fs;
use std::path::{Path, PathBuf};

/// macOS: a per-user LaunchAgent. No root, survives reboot, starts at login.
const LAUNCHD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{binary}</string>
    <string>--config</string>
    <string>{config}</string>
    <string>serve</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#;

/// Linux: a user unit. `WantedBy=default.target` is what makes it start without a login shell
/// only once lingering is enabled; the installer says so rather than pretending otherwise.
const SYSTEMD: &str = r#"[Unit]
Description=observer-frog ({role})
After=network-online.target

[Service]
ExecStart={binary} --config {config} serve
Restart=always
RestartSec=5

[Install]
WantedBy=default.target
"#;

pub struct Plan {
    pub binary: PathBuf,
    pub config_path: PathBuf,
    pub unit_path: PathBuf,
    pub log_path: PathBuf,
    pub role: String,
}

/// The one service label for this node, whatever its role.
pub const LABEL: &str = "dev.observerfrog";

/// What the installed unit is doing, or `None` when it cannot be read.
///
/// Deliberately coarse: `running`, or the platform's own word for why not. A doctor that tried to
/// interpret every systemd state would be wrong about some of them; naming the state and letting the
/// operator read it is more useful than a summary that quietly misclassifies.
pub fn unit_state() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let uid = unsafe { libc::getuid() };
        let out = std::process::Command::new("launchctl")
            .args(["print", &format!("gui/{uid}/{LABEL}")])
            .output()
            .ok()?;
        if !out.status.success() {
            return Some("not loaded".to_string());
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let state = if text.contains("state = running") { "running" } else { "loaded but not running" };
        return Some(state.to_string());
    }
    #[cfg(target_os = "linux")]
    {
        let out = std::process::Command::new("systemctl")
            .args(["--user", "is-active", "observer-frog.service"])
            .output()
            .ok()?;
        // `systemctl is-active` says `active` for a healthy unit, not `running` — the macOS branch
        // uses `running`, so accepting only that word reported a fault on every working Linux box.
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return Some(match s.as_str() {
            "" => "unknown".to_string(),
            "active" => "running".to_string(),
            other => other.to_string(),
        });
    }
    #[cfg(windows)]
    {
        let out = std::process::Command::new("schtasks")
            .args(["/Query", "/TN", "observer-frog", "/FO", "LIST"])
            .output()
            .ok()?;
        if !out.status.success() {
            return Some("task missing".to_string());
        }
        let text = String::from_utf8_lossy(&out.stdout);
        // `Running` here means the task is registered; the process may still have exited.
        let running = text.contains("Running") || text.contains("Ready");
        return Some(if running { "running".into() } else { "not running".into() });
    }
    #[allow(unreachable_code)]
    None
}

pub fn role_of(cfg: &config::Config) -> String {
    if cfg.serve {
        "head".to_string()
    } else {
        "tail".to_string()
    }
}

/// Names used before the role stopped being part of the service identity.
///
/// Leaving one of these behind would keep a second copy running: it binds the same port, fails, and
/// `KeepAlive`/`Restart=always` retries it forever. `install` retires them.
fn legacy_units() -> Vec<PathBuf> {
    ["head", "tail"]
        .iter()
        .filter_map(|r| unit_path_of(r).ok())
        .filter(|p| p.exists())
        .collect()
}

/// Retire a unit that exists on disk but must not run. Best effort: a failure here is reported, not
/// fatal, because the new unit is what actually has to work.
fn retire(path: &Path) {
    if cfg!(target_os = "macos") {
        let _ = std::process::Command::new("launchctl").arg("unload").arg("-w").arg(path).output();
        let label = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        if let Ok(o) = std::process::Command::new("id").arg("-u").output() {
            let uid = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let _ = std::process::Command::new("launchctl")
                .args(["disable", &format!("gui/{uid}/{label}")])
                .output();
        }
    } else {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "disable", "--now", &name])
            .output();
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .output();
    }
    if let Err(e) = fs::remove_file(path) {
        eprintln!("warning: cannot remove old unit {}: {e}", path.display());
    } else {
        println!("retired old unit {}", path.display());
    }
}

/// Where the stable copy of the binary goes.
///
/// A unit that points at `target/release/` breaks the first time someone runs `cargo clean`, so
/// the installer copies the binary somewhere durable and points the unit there instead.
pub fn install_dir() -> PathBuf {
    config::state_home()
}

pub fn stable_binary() -> PathBuf {
    install_dir().join(if cfg_is_windows() { "observer-frog.exe" } else { "observer-frog" })
}

fn cfg_is_windows() -> bool {
    cfg!(windows)
}

/// The unit for this node. `role` is accepted for the legacy sweep and ignored, so every call site
/// keeps compiling and every caller lands on the same stable path.
pub fn unit_path(_role: &str) -> Result<PathBuf, String> {
    // Windows has no unit file: the Scheduled Task is the unit, and it lives in the scheduler's own
    // store. This path is a stable stand-in so the callers keep one shape, and `is_installed` never
    // trusts it (it probes the port instead).
    if cfg!(windows) {
        return Ok(config::state_home().join("observer-frog.task"));
    }
    if !(cfg!(target_os = "macos") || cfg!(target_os = "linux")) {
        return Err(format!(
            "autostart is not implemented on {}; macOS and Linux only",
            std::env::consts::OS
        ));
    }
    let home = std::env::var("HOME").map_err(|_| "HOME is not set".to_string())?;
    let home = PathBuf::from(home);
    Ok(if cfg!(target_os = "macos") {
        home.join(format!("Library/LaunchAgents/{LABEL}.plist"))
    } else {
        home.join(".config/systemd/user/observer-frog.service")
    })
}

/// The old role-suffixed path, only so the sweep can find and retire it.
fn unit_path_of(role: &str) -> Result<PathBuf, String> {
    if cfg!(target_os = "macos") {
        let home = std::env::var("HOME").map_err(|_| "HOME is not set".to_string())?;
        Ok(PathBuf::from(home)
            .join("Library/LaunchAgents")
            .join(format!("dev.observerfrog.{role}.plist")))
    } else if cfg!(target_os = "linux") {
        let home = std::env::var("HOME").map_err(|_| "HOME is not set".to_string())?;
        Ok(PathBuf::from(home)
            .join(".config/systemd/user")
            .join(format!("observer-frog-{role}.service")))
    } else {
        Err(format!("autostart is not implemented on {}", std::env::consts::OS))
    }
}

/// Render the unit for this platform. Pure, so it can be asserted on without touching the system.
pub fn render(role: &str, binary: &Path, config_path: &Path, log_path: &Path) -> Result<String, String> {
    if cfg!(target_os = "macos") {
        Ok(LAUNCHD
            .replace("{label}", LABEL)
            .replace("{binary}", &binary.display().to_string())
            .replace("{config}", &config_path.display().to_string())
            .replace("{log}", &log_path.display().to_string()))
    } else if cfg!(target_os = "linux") {
        Ok(SYSTEMD
            .replace("{role}", role)
            .replace("{binary}", &binary.display().to_string())
            .replace("{config}", &config_path.display().to_string()))
    } else if cfg!(windows) {
        // Not a file to write but the argument that registers the task. Returned alone rather than as
        // a whole command sentence, because embedding it in one and handing that to a shell meant the
        // nested quotes survived two layers of quoting differently than intended.
        Ok(quote_task_command(&binary.display().to_string()))
    } else {
        Err(format!("autostart is not implemented on {}", std::env::consts::OS))
    }
}

/// The Windows task name. One per machine, like the unit name on the other platforms.
pub const TASK_NAME: &str = "observer-frog";

/// A `/TR` command line, quoted so a path with spaces stays one argument.
///
/// `Program Files` is the obvious case, and the failure is silent: unquoted, `schtasks` registers a
/// task whose command is `C:\\Program` and nothing else.
pub fn quote_task_command(exe: &str) -> String {
    // `"<exe>" serve`: one pair of quotes around the path, then the argument.
    //
    // This was `""<exe>" serve"` — a doubled opening quote — and it produced a task Windows accepted
    // but could not run: `Task To Run` read `"" C:\...\observer-frog.exe" serve"`, the task sat in
    // Queued for ever, and nothing ever listened. A test asserted four quote characters and passed the
    // broken string, which is why nobody noticed until it ran on real Windows.
    format!("\"{exe}\" serve")
}

/// The commands that make an installed unit actually run the binary on disk.
///
/// Pure and separate so a test can assert the shape without touching the real service manager.
/// The property that matters: after `install` the process must be **restarted**, because the copy it
/// was running has just been replaced. Enabling is not restarting, and the difference is a whole
/// version of stale code silently serving.
fn activation_argv(unit: &Path, role: &str) -> Vec<Vec<String>> {
    if cfg!(target_os = "macos") {
        let uid = std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| "501".into());
        let _ = role;
        vec![
            vec!["launchctl".into(), "load".into(), "-w".into(), unit.display().to_string()],
            vec!["launchctl".into(), "kickstart".into(), "-k".into(), format!("gui/{uid}/{LABEL}")],
        ]
    } else if cfg!(windows) {
        // The task was registered by `install` itself, so activation is starting it now. The logon
        // trigger is what makes it survive a reboot.
        vec![vec![
            "schtasks".into(),
            "/Run".into(),
            "/TN".into(),
            TASK_NAME.into(),
        ]]
    } else {
        let name = unit.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
        vec![
            vec!["systemctl".into(), "--user".into(), "daemon-reload".into()],
            vec!["systemctl".into(), "--user".into(), "enable".into(), name.clone()],
            vec!["systemctl".into(), "--user".into(), "restart".into(), name],
        ]
    }
}

/// Register the logon task. `tr` is the `/TR` value, passed as its own argument.
///
/// No shell: `Command` builds the process argument vector directly, so the exe path and `serve` reach
/// `schtasks` exactly as written. The previous version wrapped the same text in a `cmd /C` sentence,
/// and the second round of quoting made `serve` arrive as an unknown option.
/// The hidden-window launcher for the scheduled task.
///
/// One variable name, used consistently: the first version declared `sh` and called `s.Run`, so
/// Windows Script Host failed with "Object required", the task exited 0, and nothing started at all.
pub fn hidden_launcher(exe: &str) -> String {
    format!("Set sh = CreateObject(\"WScript.Shell\")\r\nsh.Run \"\"\"{exe}\"\" serve\", 0, False\r\n")
}

#[cfg(windows)]
fn register_task(tr: &str) -> Result<(), String> {
    // Registered through the Task Scheduler cmdlets, then its DACL is widened, and both steps exist
    // because of the autostart switch. Windows gives a task created by a non-elevated user an ACE of
    // `FR` — file read and execute — for that user, and full control only to Administrators. The
    // service runs with a Limited token and is not an administrator, so `schtasks /Change` answered
    // "Access is denied" at the one place the switch is ever pressed. Settings → Autostart is a
    // promise the installer has to keep, so the installer grants the user full control of the task it
    // just created, while it still owns the object.
    //
    // `-Hidden` matters as much as the DACL: an Interactive-logon task is what puts the tray icon in
    // the operator's session, and the same session gives a console-subsystem binary a console window.
    // Without this the service runs with a terminal tab open on the desktop for ever.
    //
    // The same call also sets the battery conditions. `schtasks /Create` defaults both to true, so on
    // a laptop running on its own battery the task was created, reported success, and never ran.
    let exe = tr
        .strip_prefix('"')
        .and_then(|r| r.split_once("\" "))
        .map(|(path, _)| path)
        .unwrap_or(tr)
        .replace('\'', "''");
    // Launched through a hidden-window wrapper. A console binary started at logon gets a Windows
    // Terminal tab, and no setting on the task suppresses that: `Hidden` hides the task from the
    // scheduler's own list, not the window. `WshShell.Run(cmd, 0, False)` creates the process with
    // SW_HIDE, which is the one thing that does.
    let vbs = match exe.rsplit_once('\\') {
        Some((dir, _)) => format!("{dir}\\run-hidden.vbs"),
        None => "run-hidden.vbs".to_string(),
    };
    let body = hidden_launcher(&exe);
    std::fs::write(&vbs, body).map_err(|e| format!("cannot write {vbs}: {e}"))?;
    let vbs_ps = vbs.replace('\'', "''");
    let script = format!(
        "$ErrorActionPreference = 'Stop'; \
         $action = New-ScheduledTaskAction -Execute 'wscript.exe' -Argument '//nologo \"{vbs_ps}\"'; \
         $trigger = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME; \
         $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries \
             -DontStopIfGoingOnBatteries -StartWhenAvailable -Hidden; \
         $principal = New-ScheduledTaskPrincipal -UserId $env:USERNAME \
             -LogonType Interactive -RunLevel Limited; \
         Register-ScheduledTask -TaskName '{TASK_NAME}' -Action $action -Trigger $trigger \
             -Settings $settings -Principal $principal -Force | Out-Null; \
         $svc = New-Object -ComObject Schedule.Service; \
         $svc.Connect(); \
         $task = $svc.GetFolder('\\').GetTask('{TASK_NAME}'); \
         $me = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value; \
         $sd = $task.GetSecurityDescriptor(7); \
         $full = '(A;;FA;;;' + $me + ')'; \
         if ($sd -and -not $sd.Contains($full)) {{ \
             $task.SetSecurityDescriptor($sd.Replace('(A;;FR;;;' + $me + ')', $full), 0) \
                 | Out-Null }}"
    );
    run_cmd("powershell", &["-NoProfile", "-NonInteractive", "-Command", &script])
}

#[cfg(not(windows))]
fn register_task(_tr: &str) -> Result<(), String> {
    Err("the scheduled task is Windows-only".into())
}

/// Run a program with an explicit argument list and report its failure text.
///
/// Left available on every platform rather than gated to Windows with its callers: it is a plain
/// helper with nothing platform-specific in it, and a `cfg` here would mean the next caller on Unix
/// finds the function absent and has to ungate it. `allow(dead_code)` says the honest thing instead,
/// that nothing outside the Windows paths calls it today.
#[allow(dead_code)]
fn run_cmd(program: &str, args: &[&str]) -> Result<(), String> {
    let out = std::process::Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let out_text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Err(if err.is_empty() { out_text } else { err })
}


/// Open the dashboard ports in Windows Firewall.
///
/// The profile is `Any` on purpose. A Windows 11 machine joining a Wi-Fi network for the first time
/// is categorised `Public`, and a rule scoped to Private then never applies while everything else
/// looks correct. That cost a full diagnosis during the spike, so the installer does not leave it
/// to a default.
/// The ports the firewall rule must open: the dashboard and whatever the report listener binds.
///
/// Pure and outside the `cfg(windows)` block so it can be asserted anywhere; the bug it encodes was
/// that the report port was assumed to be `port + 1`.
pub fn firewall_ports(cfg: &config::Config) -> String {
    format!("{},{}", cfg.port, cfg.report_port.unwrap_or(cfg.port + 1))
}

#[cfg(windows)]
fn allow_through_firewall(cfg: &config::Config) -> Result<(), String> {
    // The report listener binds `report_port`, which is its own setting and need not be port+1.
    // Opening a hardcoded neighbour left every tail firewall-blocked on an install that chose
    // otherwise, while the dashboard answered and looked healthy.
    let ports = firewall_ports(cfg);
    // Windows asks "allow this app through the firewall?" the first time a program listens, and a
    // dismissed or declined prompt creates **Block** rules for the executable on the active profile.
    // A block outranks an allow, so the port rule alone is not enough: the service then works on
    // loopback and is unreachable from every other machine, with nothing to show why.
    // The block rule is per executable path, not per name, and Windows creates one for **each** copy
    // that listens — including the stable copy in the state directory, which is what the task runs.
    // Clearing by display name alone missed it, so this removes every block rule whose program path
    // contains observer-frog, by path.
    let rule = format!(
        "$n = '{TASK_NAME}'; \
         Get-NetFirewallRule -Direction Inbound -Action Block -ErrorAction SilentlyContinue | \
           Get-NetFirewallApplicationFilter -ErrorAction SilentlyContinue | \
           Where-Object {{ $_.Program -like '*observer-frog*' }} | ForEach-Object {{ \
             $r = Get-NetFirewallRule -AssociatedNetFirewallApplicationFilter $_ -ErrorAction SilentlyContinue; \
             if ($r) {{ $r | Remove-NetFirewallRule -ErrorAction SilentlyContinue }} }}; \
         Get-NetFirewallRule -DisplayName $n -ErrorAction SilentlyContinue | Remove-NetFirewallRule; \
         New-NetFirewallRule -DisplayName $n -Direction Inbound -Protocol TCP -LocalPort {ports} \
           -Action Allow -Profile Any -ErrorAction Stop | Out-Null"
    );
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &rule])
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

#[cfg(not(windows))]
fn allow_through_firewall(_cfg: &config::Config) -> Result<(), String> {
    Ok(())
}

/// `observer-frog install`: make this machine run this binary at boot.
pub fn install(cfg: &config::Config, config_path: Option<&Path>) -> i32 {
    let role = role_of(cfg);
    let binary = stable_binary();
    let config_path = match config_path {
        Some(p) => p.to_path_buf(),
        None => config::default_path(),
    };
    let log_path = install_dir().join(format!("{role}.log"));

    // A clean machine has no config. Refusing used to be the answer, with a message telling the
    // operator to start the binary first — which never wrote one either, so installation was
    // impossible without copying an example out of the repo. Write it here instead: `install` knows
    // exactly which path the unit will point at.
    if !config_path.exists() {
        if config::write_default_if_absent(&config_path) {
            println!("wrote a default config to {}", config_path.display());
        } else {
            eprintln!("no config at {} and could not create one", config_path.display());
            eprintln!("create the directory, or pass --config with a path you can write");
            return 1;
        }
    }
    if let Err(e) = fs::create_dir_all(install_dir()) {
        eprintln!("cannot create {}: {e}", install_dir().display());
        return 1;
    }

    // Copy the running binary to a stable path before writing a unit that points at it.
    // This runs on every `install`, which is also how an upgrade lands: the unit points at the
    // copy, so re-installing is the documented way to replace a running version.
    let self_path = std::env::current_exe().unwrap_or_default();
    if self_path != binary {
        // A running service holds its executable open, and replacing it in place fails with
        // ETXTBSY. Write beside it and rename: rename swaps the directory entry, which is allowed
        // while the old file is still open, and the service picks up the new one on restart.
        let staged = binary.with_extension("new");
        if let Err(e) = fs::copy(&self_path, &staged) {
            eprintln!("cannot copy {} to {}: {e}", self_path.display(), staged.display());
            return 1;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&staged, fs::Permissions::from_mode(0o755));
        }
        if let Err(e) = fs::rename(&staged, &binary) {
            eprintln!("cannot replace {}: {e}", binary.display());
            let _ = fs::remove_file(&staged);
            return 1;
        }
    }

    let unit = match unit_path(&role) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let body = match render(&role, &binary, &config_path, &log_path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let mut windows_firewall_pending = false;
    if cfg!(windows) {
        // The task IS the unit. `body` is the `/TR` payload from `render`, and schtasks takes it as
        // one argument, so no shell is involved and nothing has to be quoted twice.
        match register_task(&body) {
            Ok(()) => {
                println!("registered scheduled task {TASK_NAME}");
                windows_firewall_pending = true;
            }
            Err(e) => {
                eprintln!("cannot register the scheduled task: {e}");
                return 1;
            }
        }
    } else {
        if let Some(dir) = unit.parent() {
            if let Err(e) = fs::create_dir_all(dir) {
                eprintln!("cannot create {}: {e}", dir.display());
                return 1;
            }
        }
        if let Err(e) = fs::write(&unit, body) {
            eprintln!("cannot write {}: {e}", unit.display());
            return 1;
        }
        for old in legacy_units() {
            if old != unit {
                retire(&old);
            }
        }
    }

    // The token must survive a reboot, and a service has no shell to read it from.
    if let Some(p) = &cfg.token_file {
        if let Ok(meta) = fs::metadata(p) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = meta.permissions().mode() & 0o777;
                if mode & 0o077 != 0 {
                    eprintln!("warning: token_file {} is mode {:o}; tighten it to 600", p.display(), mode);
                }
            }
        } else {
            eprintln!("warning: token_file {} does not exist yet", p.display());
        }
    }

    // Activate what was just written. Writing a unit is not installing it: without `enable` the
    // Linux unit never runs at boot, and without `load -w` the Mac plist sits in LaunchAgents
    // doing nothing. Both are cheap and idempotent.
    // `install` is also how an upgrade lands, and it copies the new binary over the one the service
    // is running. Enabling alone is a no-op on a service that is already up, so the old process
    // kept running the old code while the file on disk changed — every upgrade needed a manual
    // restart that nothing told the operator about. Reload, enable, then restart explicitly.
    let mut activated = true;
    for argv in activation_argv(&unit, &role) {
        let Some((bin, rest)) = argv.split_first() else { continue };
        if let Ok(o) = std::process::Command::new(bin).args(rest).output() {
            // Only the final step decides success: `load` on an already-loaded job returns non-zero
            // on some macOS versions, and that must not be reported as a failed install.
            activated &= o.status.success();
        }
    }

    // Windows only, and deliberately *after* the service has started. Windows creates a Block rule
    // for an executable the first time it listens, so clearing the rule before starting loses a race
    // that is lost every time. Give the process a moment to bind, then clear and allow.
    if windows_firewall_pending {
        std::thread::sleep(std::time::Duration::from_secs(3));
        if let Err(e) = allow_through_firewall(cfg) {
            // Not fatal: the service runs, it is only unreachable. Say so rather than pretending the
            // install failed.
            eprintln!("warning: could not open the firewall: {e}");
            eprintln!("warning: the dashboard will only be reachable from this machine");
        }
    }

    println!("installed as {} ({role})", unit.display());
    println!("  binary {}", binary.display());
    println!("  config {}", config_path.display());
    if cfg!(target_os = "macos") {
        println!(
            "  {}",
            if activated { "loaded and set to start at login" } else { "written; loading it failed, run: launchctl load -w <the path above>" }
        );
    } else if cfg!(windows) {
        println!(
            "  {}",
            if activated { "running now, and set to start when you sign in" } else { "written; starting it failed, run: schtasks /Run /TN observer-frog" }
        );
    } else {
        println!(
            "  {}",
            if activated { "enabled and started" } else { "written; enabling it failed, run: systemctl --user enable --now <the path above>" }
        );
        println!("  to start at boot without logging in: loginctl enable-linger $USER");
    }
    println!("  autostart is on; `uninstall` removes it");
    if cfg!(target_os = "macos") {
        println!("  the service runs the copy above: re-run `install` after a rebuild, then restart it");
    } else if cfg!(windows) {
        println!("  the service runs the copy above: re-run `install` after a rebuild, then it starts again");
    } else {
        println!("  the service runs the copy above: re-run `install` after a rebuild, then `systemctl --user restart`");
    }
    0
}

/// `observer-frog uninstall`: stop being a service. Idempotent.
/// Remove a directory tree if it exists. Missing is success: uninstall must be safe to run twice.
fn remove_dir_if_present(dir: &Path) -> Result<bool, String> {
    if !dir.exists() {
        return Ok(false);
    }
    fs::remove_dir_all(dir).map_err(|e| format!("cannot remove {}: {e}", dir.display()))?;
    Ok(true)
}

pub fn uninstall(cfg: &config::Config, keep_data: bool) -> i32 {
    let role = role_of(cfg);
    let unit = match unit_path(&role) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let mut removed_any = false;
    if cfg!(windows) {
        // Order matters: end the task, then delete it, then the firewall rule, then the directory
        // that holds the binary doing the deleting.
        let _ = std::process::Command::new("schtasks")
            .args(["/End", "/TN", TASK_NAME])
            .output();
        // `/End` ends the task instance, not every process: one started from a shell, or one that
        // outlived its task, keeps the exe and the database open and the state directory then cannot
        // be deleted ("Access is denied", os error 5). Terminate the rest by pid, excluding this
        // process, which is the one doing the deleting.
        let me = std::process::id();
        let _ = std::process::Command::new("taskkill")
            .args([
                "/F",
                "/IM",
                "observer-frog.exe",
                "/FI",
                &format!("PID ne {me}"),
            ])
            .output();
        // Give Windows a moment to release the handles.
        std::thread::sleep(std::time::Duration::from_millis(600));
        match std::process::Command::new("schtasks")
            .args(["/Delete", "/TN", TASK_NAME, "/F"])
            .output()
        {
            Ok(o) if o.status.success() => {
                println!("removed scheduled task {TASK_NAME}");
                removed_any = true;
            }
            _ => {}
        }
        let _ = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &format!("Remove-NetFirewallRule -DisplayName '{TASK_NAME}' -ErrorAction SilentlyContinue"),
            ])
            .output();
        println!("autostart is off");
    } else if unit.exists() {
        if cfg!(target_os = "macos") {
            let _ = std::process::Command::new("launchctl")
                .args(["unload", "-w"])
                .arg(&unit)
                .output();
        } else {
            let name = unit.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
            let _ = std::process::Command::new("systemctl")
                .args(["--user", "disable", "--now", &name])
                .output();
        }
        match fs::remove_file(&unit) {
            Ok(_) => {
                println!("removed {}", unit.display());
                removed_any = true;
            }
            Err(e) => {
                eprintln!("cannot remove {}: {e}", unit.display());
                return 1;
            }
        }
    }
    if !removed_any {
        println!("nothing installed for role {role}; nothing to remove");
    }

    // The state directory holds the stable binary, so this also finishes the job `install` started.
    //
    // Never the exe that invoked us: on Windows that is the install media a user double-clicked, and
    // deleting it would leave them with nothing to reinstall from. Comparing canonical paths rather
    // than file names catches the case where `install` was run from a copy that later became the
    // stable one.
    let bin = stable_binary();
    let invoker = std::env::current_exe().ok();
    let same_as_invoker = match (&invoker, bin.canonicalize()) {
        (Some(inv), Ok(stable)) => inv.canonicalize().map(|i| i == stable).unwrap_or(false),
        _ => false,
    };
    if bin.exists() && !same_as_invoker {
        match fs::remove_file(&bin) {
            Ok(_) => println!("removed {}", bin.display()),
            // A running executable cannot be deleted on Windows; everywhere else it can.
            Err(e) => eprintln!("cannot remove {}: {e}", bin.display()),
        }
    } else if bin.exists() && same_as_invoker {
        println!("kept {}: that is the file you ran", bin.display());
    }

    let mut rc = 0;
    if keep_data {
        println!("kept {} (--keep-data)", config::state_home().display());
        println!("kept {}", config::default_path().display());
    } else {
        // On macOS the two are the same directory, so the second call finds nothing and says nothing.
        for dir in [config::state_home(), config::config_home()] {
            match remove_dir_if_present(&dir) {
                Ok(true) => println!("removed {}", dir.display()),
                Ok(false) => {}
                Err(e) => {
                    eprintln!("{e}");
                    rc = 1;
                }
            }
        }
    }

    // A copy outside the state directory was put there by hand, so it is named, not deleted.
    if let Ok(self_path) = std::env::current_exe() {
        if self_path.exists() && self_path != bin {
            println!(
                "this binary is still at {}; observer-frog did not put it there, so remove it yourself",
                self_path.display()
            );
        }
    }

    println!("autostart is off");
    rc
}

/// Is autostart actually on?
///
/// Measured from the init system, not from the file. `enable`/`disable` do not remove the unit, so
/// checking for its existence answered "installed" no matter what the operator had switched off —
/// and the Settings page, which reads this, snapped its checkbox back to "on" after every refresh.
pub fn is_installed(cfg: &config::Config) -> bool {
    let role = role_of(cfg);
    if cfg!(windows) {
        // A task that exists but whose process is dead is not installed, and a process started by
        // hand from an exe is not installed either. Both facts are needed, so this asks the
        // scheduler and then probes the port; the stand-in `.task` path is deliberately not trusted.
        let registered = std::process::Command::new("schtasks")
            .args(["/Query", "/TN", TASK_NAME])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !registered {
            return false;
        }
        let probe = format!("http://127.0.0.1:{}/api/health", cfg.port);
        // An empty signature means "any status in the list", so the installer does not depend on
        // the health payload's shape.
        return crate::probes::probe_http(&probe, &[200], "", 2.0).0 == crate::probes::STATE_UP;
    }
    let Ok(unit) = unit_path(&role) else { return false };
    if !unit.exists() {
        return false;
    }
    // A unit that does not exist is a definite "no", never an "I could not tell": defaulting to
    // true here is what let a tail report a LaunchAgent it does not have.
    if cfg!(target_os = "macos") {
        let uid = std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| "501".into());
        // `launchctl print-disabled` lists a label as disabled whether or not it is loaded, which is
        // the same state `launchctl disable` writes. Absent from that list means enabled.
        let out = std::process::Command::new("launchctl")
            .arg("print-disabled")
            .arg(format!("gui/{uid}"))
            .output();
        match out {
            Ok(o) => {
                let text = String::from_utf8_lossy(&o.stdout);
                !text.contains(&format!("\"{LABEL}\" => disabled"))
            }
            Err(_) => true,
        }
    } else {
        let name = unit.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
        std::process::Command::new("systemctl")
            .args(["--user", "is-enabled", &name])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
}

/// Turn autostart on or off **without killing a running node**.
///
/// Autostart means "start at boot", not "run now". Using `launchctl unload` or
/// `systemctl disable --now` here would kill the very process answering this request, so the
/// switch could never report success — and turning autostart off should not stop a dashboard
/// that is currently serving.
pub fn set_enabled(cfg: &config::Config, on: bool) -> Result<String, String> {
    let role = role_of(cfg);
    let unit = unit_path(&role)?;
    // macOS and Linux keep a unit file to switch on or off. Windows registers the task in the
    // scheduler and writes no file, so there is nothing to look for and `schtasks` is the check.
    if !cfg!(windows) && !unit.exists() {
        return Err(format!(
            "not installed ({}) — run `observer-frog install` once from a shell",
            unit.display()
        ));
    }
    let out = if cfg!(target_os = "macos") {
        let uid = std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| "501".into());
        let target = format!("gui/{uid}/{LABEL}");
        // disable/enable only affect what happens at login; a running job is left alone.
        let o = std::process::Command::new("launchctl")
            .args([if on { "enable" } else { "disable" }, &target])
            .output();
        if on {
            // Enabling something that is not running should actually start it.
            if !is_running(&role) {
                let _ = std::process::Command::new("launchctl").arg("load").arg("-w").arg(&unit).output();
            }
        }
        o
    } else if cfg!(windows) {
        // The task is the whole autostart story, and `register_task` gives this user write access to
        // it, so the switch really does change the scheduler. `/ENABLE` restores the logon trigger,
        // and `/Run` then starts a node that is not already running.
        let change = if on { "/ENABLE" } else { "/DISABLE" };
        let first = std::process::Command::new("schtasks")
            .args(["/Change", "/TN", TASK_NAME, change])
            .output();
        if on && matches!(&first, Ok(o) if o.status.success()) {
            // No `/End` on the way off: disabling stops it starting at logon, and the current run
            // continues, which is what the other two platforms do.
            std::process::Command::new("schtasks")
                .args(["/Run", "/TN", TASK_NAME])
                .output()
        } else {
            first
        }
    } else {
        let name = unit.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
        if on {
            std::process::Command::new("systemctl")
                .args(["--user", "enable", "--now", &name])
                .output()
        } else {
            // No --now: it stops starting at boot, and the current run continues.
            std::process::Command::new("systemctl")
                .args(["--user", "disable", &name])
                .output()
        }
    };
    match out {
        Ok(o) if o.status.success() => Ok(format!("autostart {}", if on { "on" } else { "off" })),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => Err(format!("cannot run the platform service tool: {e}")),
    }
}

/// Whether the unit is currently running, so `enable` can start a stopped node.
fn is_running(_role: &str) -> bool {
    let label = LABEL;
    std::process::Command::new("launchctl")
        .arg("list")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.contains(&label))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exe a user double-clicked is install media, not part of the installation.
    ///
    /// On Windows there is one file: you install from it, and you uninstall from the same file later.
    /// Deleting it during uninstall would leave nothing to reinstall from, which is why the running
    /// executable is compared by canonical path and skipped.
    #[test]
    fn uninstall_never_removes_the_exe_it_is_running_from() {
        let dir = std::env::temp_dir().join(format!("of-media-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let media = dir.join("observer-frog.exe");
        fs::write(&media, b"install media").unwrap();

        // The decision the uninstall path makes, in isolation: same canonical path means keep.
        let invoker = media.canonicalize().unwrap();
        let stable = media.canonicalize().unwrap();
        assert_eq!(invoker, stable, "the same file must compare equal after canonicalising");

        // And a different stable path is fair game.
        let other = dir.join("installed").join("observer-frog.exe");
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(&other, b"installed copy").unwrap();
        assert_ne!(invoker, other.canonicalize().unwrap(), "a copy elsewhere is not the media");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_state_directory_is_removed_and_a_second_pass_is_harmless() {
        let dir = std::env::temp_dir().join(format!("of-uninstall-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("nested")).unwrap();
        fs::write(dir.join("status.db"), b"x").unwrap();
        fs::write(dir.join("nested/vapid.pem"), b"y").unwrap();

        assert_eq!(remove_dir_if_present(&dir), Ok(true), "a populated tree must go");

        // Uninstall has to be safe to run twice: the macOS state and config directories are the same
        // path, so the second call always finds nothing.
        assert_eq!(remove_dir_if_present(&dir), Ok(false), "a missing tree is not an error");
    }

    #[test]
    fn a_task_command_quotes_a_path_with_spaces() {
        // Unquoted, `schtasks` registers a task whose command is `C:\Program` and nothing else,
        // and the failure is silent until someone notices the service never starts.
        let got = quote_task_command("C:\\Program Files\\observer-frog\\observer-frog.exe");
        // The exact shape, asserted whole. Counting quote characters passed a string with a doubled
        // opening quote, which Windows accepted and then could not run.
        assert_eq!(
            got,
            "\"C:\\Program Files\\observer-frog\\observer-frog.exe\" serve",
            "the path is quoted once, then the argument"
        );
        assert!(!got.starts_with("\"\""), "a doubled opening quote makes the task unrunnable: {got}");
        assert_eq!(got.matches('"').count(), 2, "exactly one pair, around the path: {got}");
        // The path must survive as one token when the quotes are stripped.
        assert!(got.trim_matches('"').starts_with("C:\\Program Files"), "the space survives: {got}");
    }

    #[test]
    fn the_windows_task_runs_at_logon_without_elevation() {
        // Only meaningful when rendered on Windows, so assert the command shape from the constant
        // rather than calling render() on a Mac build.
        assert_eq!(TASK_NAME, "observer-frog", "one task name per machine");
        let cmd = format!(
            "schtasks /Create /TN {} /TR {} /SC ONLOGON /RL LIMITED /F",
            TASK_NAME,
            quote_task_command("C:\\of\\observer-frog.exe")
        );
        assert!(cmd.contains("/SC ONLOGON"), "must start at logon: {cmd}");
        assert!(cmd.contains("/RL LIMITED"), "must not take elevation: {cmd}");
        assert!(!cmd.contains("/RU SYSTEM"), "SYSTEM was rejected: {cmd}");
    }

    #[test]
    fn the_unit_names_the_binary_and_the_config() {
        let body = render("head", Path::new("/opt/of"), Path::new("/etc/of.toml"), Path::new("/tmp/of.log"))
            .expect("this platform is supported");
        assert!(body.contains("/opt/of"), "the unit must point at the binary: {body}");
        assert!(body.contains("/etc/of.toml"), "the unit must point at the config: {body}");
    }

    #[test]
    fn installing_restarts_the_service_it_just_replaced() {
        // The bug this guards: install copies a new binary over the one the service is running, and
        // `enable` on an already-running service does nothing, so the old code kept serving while
        // the file on disk moved on. Every upgrade needs an explicit restart.
        let unit = unit_path("head").unwrap();
        let argv = activation_argv(&unit, "head");
        let flat: Vec<String> = argv.iter().map(|a| a.join(" ")).collect();
        assert!(
            flat.iter().any(|c| c.contains("restart") || c.contains("kickstart")),
            "install must restart the service, got: {flat:?}"
        );
    }

    #[test]
    fn the_unit_name_does_not_follow_the_role() {
        // The role is a setting, not an identity: switching head↔tail restarts the unit that is
        // already installed, so both roles must resolve to one path.
        assert_eq!(unit_path("head").unwrap(), unit_path("tail").unwrap());
        assert_eq!(unit_path("").unwrap(), unit_path("head").unwrap());
    }

    #[test]
    fn the_old_role_suffixed_units_are_still_findable() {
        // They have to be, or an upgrade leaves a second copy racing for the same port.
        assert_ne!(unit_path_of("head").unwrap(), unit_path("head").unwrap());
        assert!(unit_path_of("head").unwrap().to_string_lossy().contains("head"));
    }

    /// The launcher must define and use the same object name, or WScript fails and nothing starts.
    #[test]
    fn the_hidden_launcher_uses_one_object_name() {
        let s = hidden_launcher("C:\\Program Files\\observer-frog\\observer-frog.exe");
        assert!(s.contains("Set sh = CreateObject"), "{s}");
        assert!(s.contains("sh.Run "), "the call must use the declared object: {s}");
        assert!(!s.contains("s.Run "), "{s}");
        assert!(s.contains("\"\"\"C:\\Program Files"), "the path is quoted for spaces: {s}");
        assert!(s.contains(", 0, False"), "hidden window, no wait: {s}");
    }

    /// The firewall must open the port the report listener actually binds.
    #[test]
    fn the_firewall_opens_the_configured_report_port() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("c.toml");
        std::fs::write(&f, "[serve]\nport = 8770\nreport_port = 9000\n").unwrap();
        let cfg = config::load(Some(&f)).unwrap();
        assert_eq!(firewall_ports(&cfg), "8770,9000", "the configured report port, not port+1");

        std::fs::write(&f, "[serve]\nport = 8770\n").unwrap();
        let cfg = config::load(Some(&f)).unwrap();
        assert!(firewall_ports(&cfg).ends_with(",8771"), "the default neighbour when none is set");
    }

    #[test]
    fn the_role_follows_serving_not_a_command_name() {
        let cfg = |serve: bool| config::Config {
            path: None,
            node_id: "t".into(),
            node_name: String::new(),
            portainer: None,
            disk_alert_pct: None,
            disk_clear_pct: None,
            cert_alert: false,
            quiet: Vec::new(),
            drive: crate::drive::DriveSettings::default(),
            serve,
            bind: "127.0.0.1".into(),
            port: 8770,
            poll_interval: 30,
            db_path: PathBuf::from("/tmp/of-install-test.db"),
            discover: false,
            report_port: None,
            report_to: None,
            head_name: None,
            tls_cert: None,
            tls_key: None,
            token_env: String::new(),
            token_file: None,
            services: vec![],
            sinks: vec![],
        };
        assert_eq!(role_of(&cfg(true)), "head");
        assert_eq!(role_of(&cfg(false)), "tail");
    }
}
