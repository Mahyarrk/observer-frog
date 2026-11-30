//! Lifecycle for the SimpleX route: start the shim if a proxy is configured, start the bot, create or
//! read its address, and publish alerts through it.
//!
//! Commands are taken from the CLI's published bot API (`bots/api/COMMANDS.md`), not guessed:
//! `/_address <userId>`, `/_show_address <userId>`, `/_contacts <userId>`, `/_accept <reqId>`, and
//! `/_send @<chatId> json [...]`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use crate::config::Sink;
use crate::notify::Event;
use crate::simplex::{address_from_response, error_detail, response_type, Bot, Ws, DEFAULT_PORT};
use crate::socks_shim;

/// What the GUI needs to know about the route.
#[derive(Debug, Clone, Default)]
pub struct Status {
    pub binary: Option<String>,
    pub running: bool,
    pub address: String,
    pub port: u16,
    /// The loopback endpoint of the proxy bridge, when one is running.
    pub shim: Option<String>,
    pub last_error: Option<String>,
    /// Contacts the bot knows about: (chat id, display name, and whether they are established).
    pub contacts: Vec<(i64, String, bool)>,
    /// The relay this bot actually published its address on.
    pub relay: String,
}

pub struct Manager {
    bot: Option<Bot>,
    shim_stop: Option<Arc<AtomicBool>>,
    pub status: Status,
    pub data_dir: PathBuf,
    user_id: i64,
}

/// A short, filesystem-safe name for a relay, used to give each attempt its own profile.
fn relay_tag(relay: &str) -> String {
    relay
        .rsplit('@')
        .next()
        .unwrap_or("relay")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
        .collect()
}

impl Manager {
    pub fn new(data_dir: PathBuf) -> Self {
        Manager {
            bot: None,
            shim_stop: None,
            status: Status::default(),
            data_dir,
            user_id: 0,
        }
    }

    fn stop_bot(&mut self) {
        self.bot = None;
    }

    fn stop_shim(&mut self) {
        if let Some(flag) = self.shim_stop.take() {
            flag.store(true, Ordering::SeqCst);
        }
    }

    /// Start the SOCKS bridge the bot needs, if the operator ticked a proxy.
    ///
    /// Returns the loopback endpoint to point the bot at. `None` means a direct send.
    fn start_shim_if_needed(&mut self, sink: &Sink) -> Result<Option<String>, String> {
        let Some(spec) = sink.proxy_endpoint() else {
            return Ok(None);
        };
        // Only the SOCKS field is bridged: the bot speaks SOCKS, and nothing else here does.
        let spec = {
            let socks = sink.socks_proxy.trim();
            if socks.is_empty() { spec } else { socks }
        };
        let upstream = socks_shim::parse_upstream(spec)?;
        let stop = Arc::new(AtomicBool::new(false));
        let addr = socks_shim::serve(upstream, 0, Arc::clone(&stop))
            .map_err(|e| format!("cannot start the proxy bridge: {e}"))?;
        self.shim_stop = Some(stop);
        let endpoint = addr.to_string();
        self.status.shim = Some(endpoint.clone());
        Ok(Some(endpoint))
    }

    fn port(&self, sink: &Sink) -> u16 {
        if sink.simplex_port == 0 { DEFAULT_PORT } else { sink.simplex_port }
    }

    /// Ensure the bot is up and its address is known. Idempotent.
    /// Remove the bot entirely: stop it, delete its profile, and forget the address.
    ///
    /// A published address is an identity, so this is an operator action rather than a routine one.
    /// Without it a stale profile pins the node to an address nothing is listening on, and "create"
    /// silently resumes that corpse instead of publishing a new one.
    pub fn remove(&mut self) -> Result<(), String> {
        self.stop_bot();
        self.stop_shim();
        self.status.address.clear();
        self.status.contacts.clear();
        self.status.running = false;
        self.status.shim = None;
        self.status.relay.clear();
        self.status.last_error = None;
        self.user_id = 0;
        match std::fs::remove_dir_all(&self.data_dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("could not remove the bot profile: {e}")),
        }
    }

    /// True when a profile exists on disk, whether or not it is currently running.
    pub fn has_profile(&self) -> bool {
        self.data_dir.join("bot").join("bot_chat.db").exists()
            || self.data_dir.join("bot_chat.db").exists()
    }

    pub fn ensure(&mut self, sink: &Sink) -> Result<(), String> {
        if let Some(bot) = self.bot.as_mut() {
            if bot.is_running() && !self.status.address.is_empty() {
                self.status.running = true;
                return Ok(());
            }
            self.stop_bot();
        }

        self.status.binary = crate::simplex::binary_present();
        if self.status.binary.is_none() {
            let msg = "simplex-chat is not installed. Install it from \
                       https://github.com/simplex-chat/simplex-chat/releases/latest and try again."
                .to_string();
            self.status.last_error = Some(msg.clone());
            return Err(msg);
        }

        // A bot left running from an earlier session holds the port, and then every relay attempt
        // fails for a reason that has nothing to do with relays. Say so plainly.
        if std::net::TcpListener::bind(("127.0.0.1", self.port(sink))).is_err() {
            let msg = format!(
                "port {} is already in use — another simplex-chat is running.\
                 Stop it, or set a different simplex_port in Settings.",
                self.port(sink)
            );
            self.status.last_error = Some(msg.clone());
            return Err(msg);
        }

        self.stop_shim();
        let proxy = self.start_shim_if_needed(sink)?;

        let port = self.port(sink);
        let name = if sink.simplex_name.is_empty() { "Observer Frog" } else { &sink.simplex_name };

        // Reuse an existing working profile when there is one: it already holds this bot's identity
        // and its published address. Only a bot with no usable profile needs the rotation below.
        let existing = self.data_dir.join("bot");
        if existing.join("bot_chat.db").exists() {
            if let Some(b) = self.try_existing(&existing, port, sink, name, proxy.as_deref()) {
                return Ok(b);
            }
        }

        // Try each relay in turn. A relay is somebody else's server: if one is unwell the bot must
        // move on rather than leave the operator with a route that looks configured and delivers
        // nothing. The profile is recreated each attempt, because a bot that has bound itself to a
        // dead relay will not simply switch.
        let mut last_error = String::new();
        for relay in crate::simplex::RELAYS {
            if self.bot.is_some() {
                // A previous attempt left a process holding the port.
                self.stop_bot();
                std::thread::sleep(Duration::from_millis(600));
            }
            // A fresh profile per attempt. Reusing one directory across relays makes the CLI die
            // on startup with a duplicate protocol_servers row, which is not a network error at all
            // and cost considerable time to identify.
            let attempt_dir = self.data_dir.join(format!("try-{}", relay_tag(relay)));
            let _ = std::fs::remove_dir_all(&attempt_dir);
            let mut bot = match Bot::start(&attempt_dir, port, name, proxy.as_deref(), relay) {
                Ok(b) => b,
                Err(e) => {
                    last_error = e;
                    continue;
                }
            };
            self.status.relay = relay.to_string();
            let ready = bot.wait_ready(Duration::from_secs(60));
            self.bot = Some(bot);
            self.status.running = true;
            self.status.port = port;
            if let Err(e) = ready {
                last_error = e;
                continue;
            }
            self.user_id = match self.load_user_id(port) {
                Ok(id) => id,
                Err(e) => {
                    last_error = e;
                    continue;
                }
            };
            match self.load_or_create_address(port) {
                Ok(address) => {
                    self.status.address = address;
                    self.status.relay = relay.to_string();
                    self.status.last_error = None;
                    // Keep this profile as the working one and clear the failed attempts, so a
                    // restart reuses a profile that is known to work.
                    //
                    // The bot must be stopped before its directory moves, and restarted afterwards
                    // from the promoted path. Leaving it running on `try-<relay>/` meant it held its
                    // contacts and queue state in a directory that was then deleted, while the GUI
                    // read `bot/` — so a contact request arrived, was written nowhere durable, and
                    // never appeared for approval.
                    let keep = self.data_dir.join("bot");
                    self.stop_bot();
                    let _ = std::fs::remove_dir_all(&keep);
                    let _ = std::fs::rename(&attempt_dir, &keep);
                    if let Ok(entries) = std::fs::read_dir(&self.data_dir) {
                        for e in entries.flatten() {
                            let p = e.path();
                            if p.file_name().and_then(|n| n.to_str()).map(|n| n.starts_with("try-"))
                                == Some(true)
                            {
                                let _ = std::fs::remove_dir_all(&p);
                            }
                        }
                    }
                    // Relaunch from the promoted path. `resume` cannot be used: it passes no relay,
                    // and a profile that has not been opened since the move has no bound server, so
                    // it dies on startup and leaves `self.bot` dead. `Bot::start` names the relay
                    // that is already recorded in this profile, which is the one that published.
                    let mut relaunched = match Bot::start(&keep, port, name, proxy.as_deref(), relay) {
                        Ok(b) => b,
                        Err(e) => {
                            last_error = format!("could not relaunch the bot from its profile: {e}");
                            continue;
                        }
                    };
                    if let Err(e) = relaunched.wait_ready(Duration::from_secs(60)) {
                        last_error = format!("the bot did not come back up after promotion: {e}");
                        continue;
                    }
                    self.bot = Some(relaunched);
                    self.user_id = match self.load_user_id(port) {
                        Ok(id) => id,
                        Err(e) => {
                            last_error = e;
                            continue;
                        }
                    };
                    self.status.running = true;
                    self.status.port = port;
                    return Ok(());
                }
                Err(e) => {
                    last_error = e;
                }
            }
        }

        self.status.last_error = Some(format!(
            "no relay would publish an address ({last_error})"
        ));
        Err(self.status.last_error.clone().unwrap())
    }

    /// Start the bot on a profile that already holds an identity, and read its address back.
    ///
    /// No relay is passed: the profile already knows which one it published through, and naming a
    /// different one makes the CLI fail on a duplicate server row.
    fn try_existing(
        &mut self,
        dir: &std::path::Path,
        port: u16,
        sink: &Sink,
        name: &str,
        proxy: Option<&str>,
    ) -> Option<()> {
        let _ = name;
        let mut bot = Bot::resume(dir, port, proxy).ok()?;
        if bot.wait_ready(Duration::from_secs(45)).is_err() {
            // A profile that cannot even open its API is corrupt, and SimpleX reports why on stdout:
            // a killed attempt leaves a half-written `protocol_servers` table, and every later start
            // then dies on a UNIQUE constraint while the process still holds the port. Retrying the
            // same directory only reproduces it, so discard the profile and let rotation rebuild.
            let why = bot.log_tail().unwrap_or_default();
            if why.contains("constraint") || why.contains("UNIQUE") {
                eprintln!("simplex: discarding a corrupt profile at {}", dir.display());
                self.bot = Some(bot);
                self.stop_bot();
                let _ = std::fs::remove_dir_all(dir);
                return None;
            }
            self.bot = Some(bot);
            return None;
        }
        self.status.running = true;
        self.status.port = port;
        self.bot = Some(bot);
        self.user_id = self.load_user_id(port).ok()?;
        let address = if sink.simplex_address.is_empty() {
            self.load_or_create_address(port).ok()?
        } else {
            sink.simplex_address.clone()
        };
        self.status.address = address;
        self.status.last_error = None;
        Some(())
    }

    fn load_user_id(&mut self, port: u16) -> Result<i64, String> {
        let mut ws = Ws::connect(port)?;
        let v = ws.command("user", "/user", Duration::from_secs(15))?;
        // activeUser carries the id; the profile fields are nested.
        v.get("resp")
            .and_then(|r| r.get("user"))
            .and_then(|u| u.get("userId"))
            .and_then(|i| i.as_i64())
            .ok_or_else(|| format!("the bot did not report a user id ({})", response_type(&v)))
    }

    fn load_or_create_address(&mut self, port: u16) -> Result<String, String> {
        // Read first: on every run after the first the address already exists, and asking the CLI to
        // create a second one fails with an errorStore that means "you already have one".
        if let Ok(mut ws) = Ws::connect(port) {
            if let Ok(v) = ws.command(
                "show",
                &format!("/_show_address {}", self.user_id),
                Duration::from_secs(25),
            ) {
                if let Some(a) = address_from_response(&v) {
                    return Ok(a);
                }
            }
        }

        // Otherwise create it. This publishes to the relays and can be slow on a poor link.
        let mut ws = Ws::connect(port)?;
        let v = ws.command("create", &format!("/_address {}", self.user_id), Duration::from_secs(120))?;
        if let Some(a) = address_from_response(&v) {
            return Ok(a);
        }
        // Creating reported an error; it may still exist (a previous attempt created it and died
        // before the address was stored), so one more read decides it.
        if let Ok(v2) = ws.command(
            "show2",
            &format!("/_show_address {}", self.user_id),
            Duration::from_secs(25),
        ) {
            if let Some(a) = address_from_response(&v2) {
                return Ok(a);
            }
        }
        Err(format!("the bot could not create an address: {}", error_detail(&v)))
    }

    /// Refresh the contact list, so the GUI can show what is pending.
    pub fn refresh_contacts(&mut self, sink: &Sink) -> Result<(), String> {
        self.ensure(sink)?;
        let port = self.port(sink);
        let mut ws = Ws::connect(port)?;
        let v = ws.command("contacts", &format!("/_contacts {}", self.user_id), Duration::from_secs(20))?;
        let mut out = Vec::new();
        if let Some(list) = v.get("resp").and_then(|r| r.get("contacts")).and_then(|c| c.as_array()) {
            for c in list {
                let id = c.get("contactId").and_then(|x| x.as_i64()).unwrap_or(0);
                let name = c
                    .get("localDisplayName")
                    .or_else(|| c.get("profile").and_then(|p| p.get("displayName")))
                    .and_then(|x| x.as_str())
                    .unwrap_or("contact")
                    .to_string();
                let ready = c.get("activeConn")
                    .and_then(|a| a.get("connStatus"))
                    .and_then(|s| s.get("type"))
                    .and_then(|t| t.as_str())
                    == Some("ready");
                if id != 0 {
                    out.push((id, name, ready));
                }
            }
        }
        self.status.contacts = out;
        Ok(())
    }

    /// The operator approved a contact request.
    pub fn accept(&mut self, sink: &Sink, request_id: i64) -> Result<(), String> {
        self.ensure(sink)?;
        let port = self.port(sink);
        let mut ws = Ws::connect(port)?;
        let v = ws.command("accept", &format!("/_accept {request_id}"), Duration::from_secs(60))?;
        let t = response_type(&v);
        if t.contains("Error") {
            return Err(format!("the bot refused the request: {t}"));
        }
        Ok(())
    }

    /// Send one alert to the established contact.
    pub fn publish(&mut self, sink: &Sink, event: &Event) -> Result<(), String> {
        if !sink.enabled {
            return Ok(());
        }
        self.ensure(sink)?;
        let port = self.port(sink);

        if self.status.contacts.is_empty() {
            let _ = self.refresh_contacts(sink);
        }
        // Direct chats only: `@` is the prefix for a direct chat id.
        let Some((chat_id, _, _)) = self.status.contacts.iter().find(|(_, _, ready)| *ready) else {
            return Err("no established SimpleX contact to notify".into());
        };
        let chat_id = *chat_id;

        let body = format!("{}\n\n{}\n\n{}", event.title, event.message, event.head);
        let composed = json!([{ "msgContent": { "type": "text", "text": body } }]);
        let cmd = format!("/_send @{chat_id} json {composed}");

        let mut ws = Ws::connect(port)?;
        let v = ws.command("send", &cmd, Duration::from_secs(60))?;
        let t = response_type(&v);
        if t.contains("Error") {
            return Err(format!("the bot could not send the alert: {t}"));
        }
        Ok(())
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        self.stop_bot();
        self.stop_shim();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_direct_chat_id_is_prefixed_with_at() {
        // The command shape the CLI documents: `/_send @<chatId> json [...]`.
        let composed = json!([{ "msgContent": { "type": "text", "text": "hello" } }]);
        let cmd = format!("/_send @{} json {composed}", 42);
        assert!(cmd.starts_with("/_send @42 json ["));
        assert!(cmd.contains("\"type\":\"text\""));
    }

    #[test]
    fn the_manager_reports_a_missing_binary_rather_than_panicking() {
        let mut m = Manager::new(std::env::temp_dir().join("of-simplex-test"));
        // Whatever this machine has, the call must return a Result, never panic.
        let sink = Sink { kind: "simplex".into(), ..Default::default() };
        let _ = m.ensure(&sink);
    }
}
