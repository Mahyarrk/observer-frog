//! The SimpleX notification route: a supervised `simplex-chat` child plus a small WebSocket client.
//!
//! **Why the observer owns the bot.** A user's personal SimpleX client cannot serve as a bot: it
//! would send as them into real conversations, share a database with their private messages, and
//! SQLite takes one writer. So the observer creates a dedicated bot profile in its own state
//! directory and supervises the process.
//!
//! **Why a shim sits in front of the proxy.** `simplex-chat`'s SOCKS library refuses a proxy that
//! offers no-auth, and most proxies (Xray among them) offer nothing else. `socks_shim` answers the
//! handshake it insists on and forwards to the operator's real proxy. Without it the bot cannot
//! leave the machine on a network that needs a proxy at all.
//!
//! **What this module does not do.** It does not download the binary (the operator installs it), and
//! it does not accept contacts on its own: every connection is approved by the operator in Settings.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Default port the CLI's WebSocket API listens on.
pub const DEFAULT_PORT: u16 = 5225;

/// The relays the bot may use, in the order they are tried.
///
/// Named explicitly because the CLI otherwise uses a preset list compiled into the binary, and that
/// list includes `.onion` addresses — unreachable without Tor, so a bot left to its own defaults can
/// fail on a network that reaches everything else fine.
///
/// More than one because a relay is somebody else's server: during testing `smp4` and `smp16`
/// timed out on every attempt while `smp9` and `smp8` published immediately, on the same machine,
/// minutes apart. One hardcoded relay means one sick server breaks the notification channel.
pub const RELAYS: &[&str] = &[
    "smp://SkIkI6EPd2D63F4xFKfHk7I1UGZVNn6k1QWZ5rcyr6w=@smp9.simplex.im",
    "smp://0YuTwO05YJWS8rkjn9eLJDjQhFKvIYd8d4xG8X1blIU=@smp8.simplex.im",
    "smp://u2dS9sG8nMNURyZwqASV4yROM28Er0luVTx5X1CsMrU=@smp4.simplex.im",
    "smp://hejn2gVIqNU6xjtGM3OwQeuk8ZEbDXVJXAlnSBJBWUA=@smp16.simplex.im",
];

/// The first relay, kept for callers that want a single default.
pub const DEFAULT_RELAY: &str = RELAYS[0];

/// The command a caller wants the bot to run.
pub fn cmd(corr_id: &str, command: &str) -> String {
    json!({ "corrId": corr_id, "cmd": command }).to_string()
}

/// Pull the address out of whatever shape the CLI answered with.
///
/// The CLI has used more than one name for this field across versions, so the response is searched
/// for the link rather than assuming one spelling.
pub fn address_from_response(v: &Value) -> Option<String> {
    let resp = v.get("resp")?;
    for key in ["connLinkContact", "contactLink", "link", "connFullLink"] {
        match resp.get(key) {
            // The CLI returns `connLinkContact` as an object: {connFullLink, connShortLink?}.
            Some(Value::Object(o)) => {
                for inner in ["connFullLink", "connShortLink"] {
                    if let Some(s) = o.get(inner).and_then(|x| x.as_str()) {
                        if !s.is_empty() {
                            return Some(s.to_string());
                        }
                    }
                }
            }
            // Some versions and commands return a bare string instead.
            Some(Value::String(s)) if !s.is_empty() => return Some(s.clone()),
            _ => {}
        }
    }
    None
}

/// A readable failure: the response type plus whatever the CLI said about why.
///
/// A bare "chatCmdError" is useless to whoever has to fix it — the useful part is the nested
/// agent/broker error, which names the relay and the fault.
pub fn error_detail(v: &Value) -> String {
    let resp = match v.get("resp") {
        Some(r) => r,
        None => return "no response".to_string(),
    };
    let kind = response_type(v);
    let mut bits = vec![kind.clone()];

    let err = resp.get("chatError").unwrap_or(resp);
    if let Some(t) = err.get("type").and_then(|x| x.as_str()) {
        if t != kind {
            bits.push(t.to_string());
        }
    }
    // Walk the nesting the CLI actually uses:
    //   chatError -> agentError{type:BROKER, brokerErr{type:NETWORK, networkError{type:...}}}
    // Each level is either a tagged object or a bare string, so handle both.
    if let Some(agent) = err.get("agentError") {
        for key in ["type"] {
            if let Some(t) = agent.get(key).and_then(|x| x.as_str()) {
                bits.push(t.to_string());
            }
        }
        if let Some(broker) = agent.get("brokerErr") {
            if let Some(t) = broker.get("type").and_then(|x| x.as_str()) {
                bits.push(t.to_string());
            }
            if let Some(net) = broker.get("networkError") {
                if let Some(t) = net.get("type").and_then(|x| x.as_str()) {
                    bits.push(t.to_string());
                } else if let Some(s) = net.as_str() {
                    bits.push(s.to_string());
                }
            }
        }
    }
    if let Some(addr) = err
        .get("agentError")
        .and_then(|a| a.get("brokerAddress"))
        .and_then(|a| a.as_str())
    {
        // The host is the useful part; the key is noise in an error message.
        if let Some(host) = addr.rsplit('@').next() {
            bits.push(format!("at {host}"));
        }
    }
    bits.join(" / ")
}

/// The type name of a response, for reporting failures honestly.
pub fn response_type(v: &Value) -> String {
    v.get("resp")
        .and_then(|r| r.get("type"))
        .and_then(|t| t.as_str())
        .unwrap_or("unknown")
        .to_string()
}

/// A minimal WebSocket text client: one masked frame out, one reassembled message back.
///
/// A full RFC 6455 implementation is unnecessary here — the CLI speaks text frames only, never
/// fragments in practice, and never negotiates extensions. Keeping it small keeps the audit surface
/// small, which matters because this path carries the operator's alerts.
pub struct Ws {
    pub stream: TcpStream,
}

impl Ws {
    /// Connect and complete the HTTP upgrade.
    pub fn connect(port: u16) -> Result<Self, String> {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .map_err(|e| format!("cannot reach the bot on port {port}: {e}"))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| e.to_string())?;

        // A fixed key: this is loopback to a process we started, and the CLI does not verify it.
        let req = format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Key: b2JzZXJ2ZXItZnJvZy0xMjM0NTY=\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("cannot send the upgrade: {e}"))?;

        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if head.len() > 8192 {
                return Err("the bot did not answer the upgrade".into());
            }
            match stream.read(&mut byte) {
                Ok(0) => return Err("the bot closed during the upgrade".into()),
                Ok(_) => head.push(byte[0]),
                Err(e) => return Err(format!("the upgrade failed: {e}")),
            }
        }
        let head = String::from_utf8_lossy(&head);
        if !head.starts_with("HTTP/1.1 101") {
            let first = head.lines().next().unwrap_or("").to_string();
            return Err(format!("the bot refused the upgrade: {first}"));
        }
        Ok(Ws { stream })
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), String> {
        let data = text.as_bytes();
        let mask: [u8; 4] = [0x1f, 0x2e, 0x3d, 0x4c];
        let mut frame = vec![0x81u8];
        let n = data.len();
        if n < 126 {
            frame.push(0x80 | n as u8);
        } else if n < 65536 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(n as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        frame.extend(data.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        self.stream
            .write_all(&frame)
            .map_err(|e| format!("cannot send to the bot: {e}"))
    }

    fn read_n(&mut self, n: usize) -> Result<Vec<u8>, String> {
        let mut buf = vec![0u8; n];
        self.stream
            .read_exact(&mut buf)
            .map_err(|e| format!("the bot stopped answering: {e}"))?;
        Ok(buf)
    }

    /// Read one complete text message, following continuation frames.
    pub fn read_text(&mut self) -> Result<String, String> {
        let mut payload = Vec::new();
        loop {
            let b0 = self.read_n(2)?;
            let opcode = b0[0] & 0x0f;
            let masked = b0[1] & 0x80 != 0;
            let mut len = (b0[1] & 0x7f) as u64;
            if len == 126 {
                let b = self.read_n(2)?;
                len = u16::from_be_bytes([b[0], b[1]]) as u64;
            } else if len == 127 {
                let b = self.read_n(8)?;
                len = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
            }
            if len > 1_048_576 {
                return Err("the bot sent an implausibly large frame".into());
            }
            let mask = if masked { Some(self.read_n(4)?) } else { None };
            let mut data = self.read_n(len as usize)?;
            if let Some(m) = mask {
                for (i, b) in data.iter_mut().enumerate() {
                    *b ^= m[i % 4];
                }
            }
            match opcode {
                0x8 => return Err("the bot closed the connection".into()),
                0x9 => continue,
                _ => {
                    payload.extend_from_slice(&data);
                    if b0[0] & 0x80 != 0 {
                        return String::from_utf8(payload)
                            .map_err(|_| "the bot sent invalid UTF-8".into());
                    }
                }
            }
        }
    }

    /// Send a command and wait for the reply carrying the same `corrId`.
    pub fn command(&mut self, corr_id: &str, command: &str, wait: Duration) -> Result<Value, String> {
        self.send_text(&cmd(corr_id, command))?;
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!("no answer to {command} within {:?}", wait));
            }
            self.stream
                .set_read_timeout(Some(left.min(Duration::from_secs(5))))
                .ok();
            match self.read_text() {
                Ok(text) => {
                    let v: Value = match serde_json::from_str(&text) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    if v.get("corrId").and_then(|c| c.as_str()) == Some(corr_id) {
                        return Ok(v);
                    }
                }
                Err(e) => {
                    if Instant::now() >= deadline {
                        return Err(e);
                    }
                }
            }
        }
    }
}

/// The supervised bot process.
pub struct Bot {
    child: Child,
    pub port: u16,
    /// Where the child's output goes, so a failure can explain itself.
    log_path: std::path::PathBuf,
}

impl Bot {
    /// Start the CLI as a bot on `port`, with its database in `dir`.
    ///
    /// `proxy` is the loopback endpoint of our shim when the operator ticked one; the CLI is pointed
    /// at that, never straight at their proxy, because it cannot speak to a no-auth proxy at all.
    pub fn start(
        dir: &std::path::Path,
        port: u16,
        display_name: &str,
        proxy: Option<&str>,
        relay: &str,
    ) -> Result<Self, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let mut command = Command::new("simplex-chat");
        command
            .arg("-d")
            .arg(dir.join("bot"))
            .arg("-p")
            .arg(port.to_string())
            .arg("--create-bot-display-name")
            .arg(display_name)
            // Without this the preset list baked into the binary is used, onion addresses and all.
            .arg("-s")
            .arg(relay);
        // Capture the child's output. A supervised process whose stderr goes to /dev/null exits for
        // reasons nobody can see, which is exactly the state this was in when it first failed.
        if let Ok(f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("bot.log"))
        {
            let err = f.try_clone().ok();
            command.stdout(f);
            if let Some(e) = err {
                command.stderr(e);
            }
        } else {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
        if let Some(p) = proxy {
            command.arg("--socks-proxy").arg(p);
            // Deliberately NOT setting --smp-web-port-servers. With a proxy the CLI uses relays on
            // 443, and that is the combination measured to work (published an address); forcing 5223
            // through the proxy failed. Direct connections use 5223 and work on their own.
        }
        let child = command
            .spawn()
            .map_err(|e| format!("cannot start simplex-chat: {e}"))?;
        Ok(Bot { child, port, log_path: dir.join("bot.log") })
    }

    /// Start the CLI on an existing profile, without creating anything or naming a relay.
    ///
    /// Used when a profile already holds this bot's identity: the CLI rejects a second server entry
    /// for the same relay, and the profile already knows the relay it published through.
    pub fn resume(
        dir: &std::path::Path,
        port: u16,
        proxy: Option<&str>,
    ) -> Result<Self, String> {
        let mut command = Command::new("simplex-chat");
        command.arg("-d").arg(dir).arg("-p").arg(port.to_string());
        if let Some(p) = proxy {
            command.arg("--socks-proxy").arg(p);
        }
        if let Ok(f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("bot.log"))
        {
            let err = f.try_clone().ok();
            command.stdout(f);
            if let Some(e) = err {
                command.stderr(e);
            }
        } else {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
        let child = command
            .spawn()
            .map_err(|e| format!("cannot start simplex-chat: {e}"))?;
        Ok(Bot { child, port, log_path: dir.join("bot.log") })
    }

    /// The last lines the child printed, for diagnosing a startup failure.
    pub fn log_tail(&self) -> Option<String> {
        let text = std::fs::read_to_string(&self.log_path).ok()?;
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        if lines.is_empty() {
            return None;
        }
        let start = lines.len().saturating_sub(3);
        Some(lines[start..].join(" | "))
    }

    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Wait until the WebSocket API answers, or give up.
    pub fn wait_ready(&mut self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if !self.is_running() {
                // Say why, from the child's own log: "exited during startup" with no reason is the
                // kind of message that wastes an hour.
                let why = self
                    .log_tail()
                    .unwrap_or_else(|| "no output captured".to_string());
                return Err(format!("simplex-chat exited during startup: {why}"));
            }
            if let Ok(mut ws) = Ws::connect(self.port) {
                // A cheap command proves the API is driving, not just listening.
                if ws.command("probe", "/user", Duration::from_secs(5)).is_ok() {
                    return Ok(());
                }
            }
            std::thread::sleep(Duration::from_millis(750));
        }
        Err("the bot did not become ready".into())
    }
}

impl Drop for Bot {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Is the CLI installed? The operator installs it; we never download it.
pub fn binary_present() -> Option<String> {
    let out = Command::new("simplex-chat").arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_is_json_with_a_correlation_id() {
        let v: Value = serde_json::from_str(&cmd("c1", "/address")).unwrap();
        assert_eq!(v["corrId"], "c1");
        assert_eq!(v["cmd"], "/address");
    }

    #[test]
    fn the_address_is_found_under_any_of_its_names() {
        let cases = [
            json!({"resp": {"type": "userContactLinkCreated", "connLinkContact": "simplex:/x"}}),
            json!({"resp": {"type": "addressCreated", "contactLink": "simplex:/y"}}),
            json!({"resp": {"type": "userContactLink", "link": "simplex:/z"}}),
        ];
        assert_eq!(address_from_response(&cases[0]).as_deref(), Some("simplex:/x"));
        assert_eq!(address_from_response(&cases[1]).as_deref(), Some("simplex:/y"));
        assert_eq!(address_from_response(&cases[2]).as_deref(), Some("simplex:/z"));
    }

    #[test]
    fn a_broker_failure_names_the_relay_and_the_fault() {
        // This exact shape came back from the CLI when a relay timed out; a bare "chatCmdError"
        // would tell an operator nothing about what to fix.
        let v = json!({"resp": {"type": "chatCmdError", "chatError": {
            "type": "errorAgent", "agentError": {
                "type": "BROKER",
                "brokerAddress": "smp://KEY=@smp4.simplex.im",
                "brokerErr": {"type": "NETWORK", "networkError": {"type": "timeoutError"}}
            }
        }}});
        let d = error_detail(&v);
        assert!(d.contains("BROKER"), "{d}");
        assert!(d.contains("timeoutError"), "{d}");
        assert!(d.contains("smp4.simplex.im"), "{d}");
        // The relay key is not useful in a message and should not be shown.
        assert!(!d.contains("KEY="), "{d}");
    }

    #[test]
    fn the_address_is_read_out_of_the_nested_contact_link() {
        // The real shape: connLinkContact is an OBJECT holding connFullLink. An earlier version of
        // this function only accepted strings, so a successful creation reported as a failure.
        let v = json!({"resp": {
            "type": "userContactLinkCreated",
            "connLinkContact": {
                "connFullLink": "simplex:/contact#/?v=6-8&smp=abc",
                "connShortLink": "https://smp9.simplex.im/a#xyz"
            }
        }});
        assert_eq!(
            address_from_response(&v).as_deref(),
            Some("simplex:/contact#/?v=6-8&smp=abc")
        );
    }

    #[test]
    fn an_error_response_yields_no_address() {
        let v = json!({"resp": {"type": "chatCmdError", "chatError": {"type": "errorAgent"}}});
        assert!(address_from_response(&v).is_none());
        assert_eq!(response_type(&v), "chatCmdError");
    }

    #[test]
    fn the_relay_is_named_explicitly_not_left_to_the_preset_list() {
        // The preset list compiled into the binary includes onion addresses, which are unreachable
        // without Tor. Pin a clearnet relay instead of inheriting a default nobody chose.
        assert!(DEFAULT_RELAY.starts_with("smp://"));
        assert!(
            DEFAULT_RELAY.contains("@smp") && !DEFAULT_RELAY.contains(".onion"),
            "the default relay must be clearnet: {DEFAULT_RELAY}"
        );
    }

    #[test]
    fn there_is_more_than_one_relay_and_none_is_onion() {
        // A single relay means a single sick server takes the notification channel down, which is
        // exactly what happened while testing. And an onion relay is unreachable without Tor.
        assert!(RELAYS.len() >= 2, "there must be a relay to fall back to");
        for r in RELAYS {
            assert!(r.starts_with("smp://"), "malformed relay: {r}");
            assert!(!r.contains(".onion"), "relay must be clearnet: {r}");
            assert!(r.contains("@smp"), "relay must name its host: {r}");
        }
        // No duplicates, or rotation would retry the same sick server.
        let mut seen = std::collections::HashSet::new();
        for r in RELAYS {
            assert!(seen.insert(*r), "duplicate relay: {r}");
        }
    }

    #[test]
    fn connecting_to_a_dead_port_fails_quickly_rather_than_hanging() {
        let started = Instant::now();
        // Port 1 on loopback refuses immediately.
        assert!(Ws::connect(1).is_err());
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
