//! Runtime wiring: poller thread + notifier + HTTP server, with self-monitoring last (I9).

use crate::config::{Config, Watcher};
use crate::notify::Notifier;
use crate::poller;
use crate::server::{self, App};
// Declared here so the poller closure can hold it: asking once per head is the difference
// between a pairing request and a flood of them.
use crate::silence;
use crate::state;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub fn init_logging(verbose: bool) {
    let level = if verbose { "debug" } else { "info" };
    let _ = std::env::var("RUST_LOG");
    // Minimal logger: timestamped lines, no crate needed.
    LOG_VERBOSE.store(verbose, Ordering::Relaxed);
    eprintln!("[observer-frog] log level: {level}");
}

static LOG_VERBOSE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Called when a node is marked silent. Kept as a function so the event is greppable and a test
/// can assert it happened without scraping stdout.
pub fn note_silence(node_id: &str, services: usize) {
    log_line(&format!("node {node_id} silent: {services} service(s) unavailable"));
}

fn log_line(msg: &str) {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    println!("{secs} {msg}");
}

/// Assemble the runtime without binding anything.
pub fn build(cfg: &Config, poller_ref: Arc<Mutex<Option<Arc<poller::Poller>>>>) -> Arc<App> {
    let _ = poller_ref;
    let mut topics = std::collections::HashMap::new();
    if let Some(first) = cfg.sinks.first() {
        topics.insert("ntfy".to_string(), first.topic.clone());
    }
    // The node's own name, resolved by Config from `[node] name` or the hostname. Recorded once so
    // an alert names the machine a person recognises rather than its database id.
    crate::notify::remember_node_name(&cfg.node_name);
    let notifier = Notifier::new(
        cfg.sinks.clone(),
        topics,
        &format!("http://{}:{}/", cfg.bind, cfg.port),
    )
    // Telegram's token and approved chats are read from here on every delivery, so a change made
    // in the GUI takes effect on the next alert instead of the next restart.
    .with_db(cfg.db_path.clone())
    // Recurring windows that silence alerts. Empty in every config that never declared one, so this
    // changes nothing for an existing install.
    .with_quiet(cfg.quiet.clone());
    let app = Arc::new(App::new(cfg.clone(), cfg.poll_interval));
    *app.notifier.lock().unwrap() = Some(notifier);
    app
}

/// How long a service stays down before it says so again.
///
/// Six hours: long enough that a definite outage is not a nuisance, short enough that an outage which
/// began overnight is on screen before the day starts. Measured from the last message sent, not from
/// the transition, so a restart mid-outage does not produce a burst of repeats at once.
pub const RE_ALERT_AFTER_S: i64 = 6 * 3600;

pub fn run(cfg: Config, config_path: Option<PathBuf>, tls: Option<(PathBuf, PathBuf)>) -> i32 {
    // No discovery here. Discovery is an action the operator takes — `discover`, or the Scan button
    // in Settings — never something a node does to itself on the way up. A monitored service is a
    // decision, and a card should mean the operator chose to watch that thing.
    //
    // This briefly lived here, to let a brand-new machine populate itself. The cost was worse than
    // the convenience: every node rescanned at boot and every five minutes after, so a service
    // nobody chose could appear on a dashboard, alert when it fell over, and be impossible to get
    // rid of without noticing it first. The Scan button already solves the new-machine case in one
    // click, and it asks first.

    let watcher_holder: Arc<Mutex<Option<Watcher>>> = Arc::new(Mutex::new(
        Watcher::new(config_path.as_deref().or(cfg.path.as_deref())).ok(),
    ));
    let poller_holder: Arc<Mutex<Option<Arc<poller::Poller>>>> = Arc::new(Mutex::new(None));
    let app = build(&cfg, Arc::clone(&poller_holder));
    // The cookie's Secure flag follows the transport, so the app has to know which one it got.
    app.tls_enabled
        .store(tls.is_some(), std::sync::atomic::Ordering::Relaxed);

    let port = match server::listen(Arc::clone(&app), &cfg.bind, cfg.port, tls.clone(), server::ListenerRole::Dashboard) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("cannot bind {}:{}: {e}", cfg.bind, cfg.port);
            return 1;
        }
    };

    // A second, plain-HTTP listener for tail reports. Tails are LAN boxes that should not manage
    // certificates; the TLS listener above exists for a phone installing the PWA. Both share one
    // App, so a report written through this port is visible immediately over TLS.
    let mut report_bound: Option<u16> = None;
    if let Some(rp) = cfg.report_port {
        if rp == cfg.port {
            eprintln!("report_port {} is the same as port; the report listener is disabled", rp);
        } else {
            match server::listen(Arc::clone(&app), &cfg.bind, rp, None, server::ListenerRole::Reports) {
                Ok(p) => report_bound = Some(p),
                Err(e) => eprintln!("cannot bind report port {}:{}: {e} (continuing without it)", cfg.bind, rp),
            }
        }
    }

    let scheme = if tls.is_some() { "https" } else { "http" };
    println!("observer-frog serving {scheme}://{}:{}/", cfg.bind, port);
    println!("  node {} ({})", cfg.node_id, cfg.node_name);
    println!("  {} service(s), poll every {}s", cfg.services.len(), cfg.poll_interval);
    println!("  database {}", cfg.db_path.display());
    if let Some(rp) = report_bound {
        let scheme = if tls.is_some() { "plain HTTP for tails" } else { "plain HTTP" };
        println!("  tail reports on {scheme} {}:{rp}/api/report", cfg.bind);
    }

    // First run: the default password, which has to be replaced before the dashboard opens. The
    // door is never unlocked just because the machine is new.
    if crate::auth::ensure_default_password(&cfg.db_path) {
        println!();
        println!("  First run. Sign in at {scheme}://{}:{}/ with:", cfg.bind, port);
        println!("    password: {}", crate::auth::DEFAULT_PASSWORD);
        println!("  You will be asked to choose a new one before the dashboard opens.");
        println!();
    } else if crate::auth::password_must_change(&cfg.db_path) {
        println!();
        println!("  Still on the default password. Sign in and change it to open the dashboard.");
        println!();
    }

    // Every node answers discovery with its dashboard port, whether or not it is collecting; only
    // the report port is conditional on serving. A scan therefore finds every machine, and the
    // answer's `report_port` is what says whether that machine will take reports.
    {
        let name = cfg.node_name.clone();
        let url = format!("{scheme}://{}:{}/", cfg.bind, port);
        let report_port = report_bound;
        let halt = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watcher_for_lan = Arc::clone(&watcher_holder);
        let boot_serve = cfg.serve;
        let boot_path = config_path.as_deref().or(cfg.path.as_deref()).map(|p| p.to_path_buf());
        std::thread::spawn(move || {
            let version = env!("CARGO_PKG_VERSION").to_string();
            // The predicate is what keeps this honest: the thread exists from boot, but it only
            // answers while the node is acting as head. Spawning it conditionally meant a node
            // that became head later never advertised until it was restarted, and one that stopped
            // being head advertised for ever.
            let still_head = move || match (&boot_path, watcher_for_lan.lock().unwrap().as_mut()) {
                (_, Some(w)) => w.refresh().serve,
                (Some(path), None) => crate::config::load(Some(path)).map(|c| c.serve).unwrap_or(boot_serve),
                (None, None) => boot_serve,
            };
            crate::lan::serve_advertisement(name, url, report_port, version, halt, still_head);
        });
    }

    // Self-monitoring begins only now that the socket is bound (invariant I9).
    let p = Arc::new(poller::Poller::new());
    *poller_holder.lock().unwrap() = Some(Arc::clone(&p));

    // True once the first container listing of this process has been recorded. A baseline, not
    // news: see containers::wave.
    static PORTAINER_BASELINE: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    let sweeper_halt = p.halt_flag();
    let asked_to_pair: Arc<Mutex<bool>> = Arc::new(Mutex::new(false));
    // Remembered from the last discovery answer: the port the head's dashboard listens on. Pairing
    // has to reach that listener, and the report address this machine holds does not name it.
    let known_dashboard_port: Arc<Mutex<Option<u16>>> = Arc::new(Mutex::new(None));
    // The dead man's switch. Only a tail can use it: it observes the reports this machine sends, and a
    // head that reports nowhere has nothing to observe.
    let mut wd = crate::watchdog::Watchdog::new();
    {
        let app = Arc::clone(&app);
        let watcher_holder = Arc::clone(&watcher_holder);
        let halt = p.halt_flag();
        let asked_to_pair = Arc::clone(&asked_to_pair);
        let known_dashboard_port = Arc::clone(&known_dashboard_port);
        std::thread::spawn(move || {
            while !halt.load(Ordering::SeqCst) {
                let cfg_now = {
                    let mut guard = watcher_holder.lock().unwrap();
                    match guard.as_mut() {
                        Some(w) => w.refresh().clone(),
                        None => app.cfg.clone(),
                    }
                };
                let interval = cfg_now.poll_interval.max(1);
                let started = Instant::now();

                // `sample_for`, not `sample`: a per-service interval needs to know which node's
                // history to ask, and the boot-time copy is not it.
                let mut rows = poller::sample_for(
                    &cfg_now.services,
                    None,
                    &cfg_now.db_path,
                    &cfg_now.node_id,
                );
                let ts = crate::db::now();

                // Containers, when this machine knows where its Portainer is. The first listing of
                // this process is a baseline: it records what is already true and says nothing, which
                // is what keeps a reboot from announcing every container that was down anyway.
                let baseline = !PORTAINER_BASELINE.swap(true, Ordering::Relaxed);
                let dashboard_url = app
                    .notifier
                    .lock()
                    .ok()
                    .and_then(|n| n.as_ref().map(|x| x.dashboard_url().to_string()))
                    .unwrap_or_default();
                let container_events =
                    crate::containers::wave(&cfg_now, &mut rows, baseline, ts, &dashboard_url);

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

                match state::apply_wave(&cfg_now.db_path, &cfg_now.node_id, &state_rows, Some(ts)) {
                    Ok(changes) => {
                        app.waves.fetch_add(1, Ordering::Relaxed);
                        // A service deleted from the config leaves its last row behind, still
                        // reading "down". Prune those here, so the dashboard and any repeat alert
                        // see only services the operator still watches.
                        if cfg_now.serve && !cfg_now.services.is_empty() {
                            let live: Vec<String> =
                                cfg_now.services.iter().map(|s| s.id.clone()).collect();
                            let removed =
                                crate::db::prune_missing_services(&cfg_now.db_path, &cfg_now.node_id, &live);
                            if removed > 0 {
                                eprintln!(
                                    "[observer-frog] dropped {removed} row(s) for services no longer in the config"
                                );
                            }
                        }
                        *app.last_wave_error.lock().unwrap() = None;
                        app.set_snapshot(rows.clone(), ts);
                        if let Some(n) = app.notifier.lock().unwrap().as_mut() {
                            // Fresh windows every wave, so a schedule saved in the UI applies at once.
                            n.set_quiet(cfg_now.quiet.clone());
                            if !changes.is_empty() {
                                n.submit(&changes);
                            }
                            // Container stops, through the same filter as everything else, so a
                            // machine pause and quiet hours cover them too.
                            if !container_events.is_empty() {
                                n.submit_events(container_events);
                            }
                            // A service that has been down for hours has said nothing since its
                            // first message. This is where it says so again, on the same wave, so the
                            // pause filter and the rate ceiling apply to repeats as well. The live
                            // list keeps a deleted service from repeating: its row outlives the
                            // config, so the config is what decides whether it still exists.
                            let live: Vec<String> =
                                cfg_now.services.iter().map(|s| s.id.clone()).collect();
                            n.due_repeats(RE_ALERT_AFTER_S, &live, &cfg_now.node_id);

                            // Disk and certificate alerts, on the same wave and through the same
                            // pause filter. Both are off unless configured, which is why this costs
                            // nothing on an install that never asked for them.
                            let disk_pct = crate::metrics::disk()
                                .get("disk_pct")
                                .and_then(|v| v.as_f64());
                            // A certificate's distance is cached by the probe that read it, so this
                            // is a table lookup rather than a second handshake.
                            let certs: Vec<(String, String, i64)> = cfg_now
                                .services
                                .iter()
                                .filter_map(|s| {
                                    crate::db::cert_days(&cfg_now.db_path, &s.id, 24 * 60 * 60)
                                        .map(|d| (s.id.clone(), s.name.clone(), d))
                                })
                                .collect();
                            let label = crate::notify::local_node_name();
                            n.host_alerts(&cfg_now, &label, disk_pct, &certs);
                            n.flush(None);

                            // The nightly Drive backup. A date comparison, not a timer: the wave
                            // already ticks, and keying on the date is what makes a machine asleep
                            // at 03:00 catch up when it wakes instead of skipping the night.
                            if cfg_now.drive.enabled {
                                let today = crate::drive_upload::local_date();
                                let hour = crate::drive_upload::local_hour();
                                let st = app.drive.lock().unwrap();
                                let last_ok = st.last_ok.clone();
                                let may = st.may_attempt();
                                drop(st);
                                let due = crate::drive::is_due(
                                    last_ok.as_deref(),
                                    &today,
                                    hour,
                                    &cfg_now.drive,
                                );
                                if due && may {
                                    let drive = Arc::clone(&app.drive);
                                    let cfg_for_run = cfg_now.clone();
                                    std::thread::Builder::new()
                                        .name("drive-nightly".into())
                                        .spawn(move || {
                                            crate::drive_upload::run_and_record(
                                                &drive,
                                                &cfg_for_run,
                                            );
                                        })
                                        .ok();
                                }
                            }
                        }
                        // One binary, both roles: this same wave is what gets reported. A separate
                        // reporter thread would probe every service a second time for nothing.
                        // Not acting as a tail, or no head paired: skip quietly. Silence here is a
                        // configured state the UI explains, not a failure to log every wave.
                        let wants_to_report = cfg_now.report_to.is_some() && cfg_now.token().is_ok();
                        if let Some(head) = cfg_now.report_to.clone().filter(|_| wants_to_report) {
                            // Classified, not string-matched: 401 needs a pairing request, 503 must
                            // not, and neither is an outage. The verdict is a type now.
                            let outcome = crate::tail::report_outcome(&cfg_now, &head, &rows, ts)
                                .unwrap_or_else(|why| crate::tail::Outcome::Unreachable { why });

                            // The switch sees every verdict, whatever else happens next. It publishes
                            // through `Notifier`, so each enabled route carries the message and one
                            // route failing does not suppress another.
                            // The head names itself in every answer. Remember it, so an alert written
                            // after the head has gone silent can still say which machine that was.
                            if let Some(name) = outcome.head_name().map(|s| s.to_string()) {
                                if cfg_now.head_name.as_deref() != Some(name.as_str()) {
                                    let path = crate::settings::target(&cfg_now);
                                    let _ = crate::settings::apply(&path, &serde_json::json!({ "head_name": name }));
                                }
                            }

                            if let Some(signal) = wd.observe(&outcome) {
                                // Remembered name first: after the head dies there is nobody to ask.
                                let head_name = cfg_now
                                    .head_name
                                    .clone()
                                    .or_else(|| crate::pair::host_of(&head))
                                    .unwrap_or_else(|| "the head".to_string());
                                let ev = crate::notify::watchdog_event(
                                    &signal,
                                    &head_name,
                                    wd.last_why(),
                                    app.notifier.lock().unwrap().as_ref().map(|n| n.dashboard_url().to_string()).as_deref().unwrap_or(""),
                                );
                                if let Some(n) = app.notifier.lock().unwrap().as_mut() {
                                    n.submit_event(ev);
                                    n.flush(None);
                                }
                            }

                            match &outcome {
                                crate::tail::Outcome::Up(_) => {
                                    app.reports_ok.fetch_add(1, Ordering::Relaxed);
                                }
                                _ => {
                                    let e = outcome.why();
                                    app.reports_failed.fetch_add(1, Ordering::Relaxed);
                                    *app.last_report_error.lock().unwrap() = Some(e.clone());
                                    log_line(&format!("report to {head} failed: {e}"));
                                    // A head that does not know this machine is the pairing case.
                                    // Ask once, then keep reporting quietly: a tail that re-asked
                                    // every wave would fill the head's list with duplicates, and a
                                    // person still has to click approve either way.
                                    if outcome.code() == Some(401) && !*asked_to_pair.lock().unwrap() {
                                        *asked_to_pair.lock().unwrap() = true;
                                        // Ask the dashboard, not the report port we just failed on:
                                        // `head` is the report address and answers only
                                        // /api/report. The advertised dashboard port is remembered
                                        // per head; without one, the default is assumed.
                                        let dport = known_dashboard_port.lock().unwrap().unwrap_or(8770);
                                        let dash = crate::pair::host_of(&head)
                                            .and_then(|h| crate::pair::probe_dashboard(&h, dport));
                                        let ask: Result<String, String> = match dash {
                                            Some((base, _tls)) => match cfg_now.token() {
                                                Ok(tok) => crate::pair::ask_head(&base, &cfg_now.node_id, &crate::config::hostname(), &tok, cfg_now.poll_interval as i64),
                                                Err(why) => Err(why),
                                            },
                                            None => Err(format!("nothing answered on {dport} as a dashboard")),
                                        };
                                        match ask {
                                            Ok(msg) => log_line(&format!("pairing: {msg}")),
                                            Err(why) => log_line(&format!("pairing request failed: {why}")),
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        app.errors.fetch_add(1, Ordering::Relaxed);
                        *app.last_wave_error.lock().unwrap() = Some(e.to_string());
                        log_line(&format!("wave failed: {e}"));
                    }
                }

                let elapsed = started.elapsed().as_secs_f64();
                let budget = interval as f64 * poller::WAVE_BUDGET_FRACTION;
                let overran = elapsed > budget;
                if overran {
                    app.dropped.fetch_add(1, Ordering::Relaxed);
                    log_line(&format!(
                        "wave took {elapsed:.1}s (budget {budget:.1}s): skipping the next tick"
                    ));
                }
                // An over-running wave used to sleep `interval - elapsed` = 0 and start again at
                // once, so the message claimed a drop that never happened and a struggling box ran
                // flat out. A full interval is what "skip the next tick" means.
                let sleep_for = if overran { interval as f64 } else { (interval as f64 - elapsed).max(0.0) };
                // Sleep in small slices so a stop request is honoured promptly.
                let mut left = sleep_for;
                while left > 0.0 && !halt.load(Ordering::SeqCst) {
                    let slice = left.min(0.25);
                    std::thread::sleep(Duration::from_secs_f64(slice));
                    left -= slice;
                }
            }
        });
    }

    // Silence sweeper: always running. Whether this node *acts* as head is a switch the operator
    // flips in Settings, and a thread that only exists when the box was ticked at boot would need a
    // process restart to follow it — the restart being exactly the thing this design removes.
    // The check is per tick instead, so ticking the box takes effect on the next wave.
    {
        let app = Arc::clone(&app);
        let halt = Arc::clone(&sweeper_halt);
        // Its own handle: this thread outlives the block, and every consumer needs one.
        let watcher_holder = Arc::clone(&watcher_holder);
        std::thread::spawn(move || {
            // Sweep four times per shortest interval, floored at 5s, so detection lands within
            // the grace window rather than a whole interval late.
            let tick: f64 = 5.0;
            // Whether the roster may still hold other machines, so it is cleared exactly once
            // after the switch rather than on every tick. Starts true even for a node that boots
            // as a tail: it may have been a head before the last restart, and those rows are still
            // on disk waiting to clutter the node picker.
            let was_head = std::sync::atomic::AtomicBool::new(true);
            // Retention runs on the same tick loop but only hourly; `0` guarantees the first tick
            // after boot prunes, so a machine that has been off for a week does not wait an hour.
            const PRUNE_INTERVAL_S: i64 = 3_600;
            let mut last_prune: i64 = 0;
            while !halt.load(Ordering::SeqCst) {
                // Acting as head is a setting, not an identity: read it every tick so the checkbox
                // takes effect within five seconds, with no restart and no unit rewrite.
                let acting_head = match watcher_holder.lock().unwrap().as_mut() {
                    Some(w) => w.refresh().serve,
                    None => app.cfg.serve,
                };
                // On the tick where this node stops acting as head, drop what it learned about
                // other machines. Doing it on the transition rather than every tick keeps a quiet
                // node cheap, and means the roster is cleared the moment the switch is flipped.
                if !acting_head && was_head.swap(false, Ordering::SeqCst) {
                    match crate::db::forget_other_nodes(&app.cfg.db_path, &app.cfg.node_id) {
                        Ok(n) if n > 0 => log_line(&format!(
                            "stopped acting as head: cleared {n} rows for other machines (keeping {})",
                            app.cfg.node_id
                        )),
                        Ok(_) => {}
                        Err(e) => log_line(&format!("could not clear the node roster: {e}")),
                    }
                } else if acting_head {
                    was_head.store(true, Ordering::SeqCst);
                }
                if !acting_head {
                    let mut left = tick;
                    while left > 0.0 && !halt.load(Ordering::SeqCst) {
                        let slice = left.min(0.25);
                        std::thread::sleep(Duration::from_secs_f64(slice));
                        left -= slice;
                    }
                    continue;
                }
                let now = crate::db::now();
                match silence::sweep(&app.cfg.db_path, now, &app.cfg.node_id) {
                    Ok(swept) => {
                        for (node_id, changes) in swept {
                            crate::runtime::note_silence(&node_id, changes.len());
                            if let Some(n) = app.notifier.lock().unwrap().as_mut() {
                                n.submit(&changes);
                                n.flush(None);
                            }
                        }
                    }
                    Err(e) => log_line(&format!("silence sweep failed: {e}")),
                }

                // Retention, once an hour, on the machine that owns the database.
                //
                // `db::prune` and its two retention constants have existed since the schema was
                // written, and nothing ever called them: only a unit test did. The table therefore
                // grew by roughly a hundred thousand rows a day with no ceiling — measured at 93k
                // rows and 56 hours of history against a documented 24-hour retention, on a box with
                // eMMC storage. Hourly rather than per-tick because deleting expired rows is cheap
                // but not free, and the tide comes in slowly.
                if now - last_prune >= PRUNE_INTERVAL_S {
                    last_prune = now;
                    match crate::db::prune(&app.cfg.db_path, Some(now)) {
                        Ok((checks, rollups)) if checks + rollups > 0 => log_line(&format!(
                            "retention: dropped {checks} expired check(s), {rollups} rollup(s)"
                        )),
                        Ok(_) => {}
                        Err(e) => log_line(&format!("retention prune failed: {e}")),
                    }
                }

                let mut left = tick;
                while left > 0.0 && !halt.load(Ordering::SeqCst) {
                    let slice = left.min(0.25);
                    std::thread::sleep(Duration::from_secs_f64(slice));
                    left -= slice;
                }
            }
        });
    }

    // Telegram: notice a chat introducing itself.
    //
    // Only a node acting as head polls. Telegram allows one `getUpdates` per bot, so a tail doing
    // this too would answer 409 for both of them — and a tail has no settings page worth approving
    // a chat on. The poll answers, per tick, which is the same shape the silence sweeper uses.
    {
        let app = Arc::clone(&app);
        let halt = Arc::clone(&sweeper_halt);
        let watcher_for_tg = Arc::clone(&watcher_holder);
        std::thread::spawn(move || {
            // The id after the last update handled. Kept in memory: Telegram holds updates for 24
            // hours, so a restart re-reads a little and `note_contact` is idempotent by chat id.
            let mut offset: i64 = 0;
            let mut last_error = String::new();
            let mut quiet_until = Instant::now();

            while !halt.load(Ordering::SeqCst) {
                let acting_head = match watcher_for_tg.lock().unwrap().as_mut() {
                    Some(w) => w.refresh().serve,
                    None => app.cfg.serve,
                };
                if !acting_head {
                    std::thread::sleep(Duration::from_secs(5));
                    continue;
                }
                // Backing off after a failure keeps a wrong token from hammering Telegram, and
                // keeps one line in the log instead of one per second.
                if Instant::now() < quiet_until {
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                }

                let Some(token) = crate::telegram::token(&app.cfg.db_path) else {
                    // No token yet: nothing to poll. This is the state before setup, not a fault.
                    std::thread::sleep(Duration::from_secs(10));
                    continue;
                };

                // A self-hosted Bot API server is a supported base, so take it from the sink the
                // same way the sender does, rather than hardcoding the public host here.
                let sink = {
                    let cfg_now = match watcher_for_tg.lock().unwrap().as_mut() {
                        Some(w) => w.refresh().clone(),
                        None => app.cfg.clone(),
                    };
                    cfg_now.telegram_sink()
                };

                // 25 s is the documented long-poll window. It also means one request per 25 s
                // rather than a spin, which matters on a Celeron.
                match crate::telegram_api::get_updates(&sink, &token, offset, 25) {
                    Ok(doc) => {
                        if !last_error.is_empty() {
                            log_line("telegram: polling resumed");
                            last_error.clear();
                        }
                        let batch = crate::telegram::parse_updates(&doc);
                        if !batch.is_empty() {
                            offset = crate::telegram::next_offset(&batch, offset);
                        }
                        for msg in batch {
                            // A bot cannot approve itself, and neither can anything claiming to be.
                            if msg.from_bot {
                                continue;
                            }
                            let newly = crate::telegram::note_contact(
                                &app.cfg.db_path,
                                &msg.chat_id,
                                &msg.username,
                                &msg.first_name,
                                crate::db::now(),
                            )
                            .unwrap_or(false);
                            let who = if msg.username.is_empty() {
                                msg.first_name.clone()
                            } else {
                                format!("@{}", msg.username)
                            };
                            if newly {
                                log_line(&format!(
                                    "telegram: chat {who} asked to be approved (waiting in Settings)"
                                ));
                                // One reply, telling them where to look. Not a confirmation, because
                                // nothing works yet.
                                if let Err(e) = crate::telegram_api::send_message(
                                    &sink,
                                    &token,
                                    &msg.chat_id,
                                    &crate::telegram_api::pending_reply(),
                                ) {
                                    log_line(&format!("telegram: could not reply to {who}: {e}"));
                                }
                            } else {
                                // Already known: approved, or still pending. Say nothing; a chat that
                                // messages repeatedly must not be answered repeatedly.
                                let _ = who;
                            }
                        }
                    }
                    Err(why) => {
                        if why != last_error {
                            log_line(&format!("telegram: {why}"));
                            last_error = why;
                        }
                        // A refused token will not fix itself in a second, and a 409 means another
                        // poller exists; neither is worth retrying instantly.
                        quiet_until = Instant::now() + Duration::from_secs(60);
                    }
                }
            }
        });
    }

    // Park the main thread; Ctrl-C ends the process.
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}
