//! Container states from Portainer's API.
//!
//! Deliberately not a Docker socket: reading a socket needs the docker group or a privileged
//! container, and this program installs as the operator's own user. Portainer is a separate service
//! that has been given that access explicitly, answers over HTTP, and behaves the same on every
//! platform, so it is the door.
//!
//! Note "given explicitly": a bare-binary Portainer is in no group by default and cannot read
//! `/var/run/docker.sock` either. That is why [`Fetch::SocketUnreadable`] exists rather than being a
//! theoretical state — the first real install reported six containers missing for exactly this
//! reason, and before that a second one: no environment had been created at all.
//!
//! One call lists every container, so N containers cost one request per refresh rather than N.
//!
//! Nothing here knows how many containers there are, what they are called, or which compose project
//! they belong to. Whatever the endpoint reports is the answer.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a listing is reused. The poller runs a wave every 15 to 60 seconds and may probe a dozen
/// containers in it; this keeps that to one request.
const TTL: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, PartialEq)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub image: String,
    /// Portainer's own wording: running, exited, created, paused, restarting, dead.
    pub state: String,
}

impl Container {
    /// Running is the only state that counts as healthy. Paused included: a paused container is not
    /// doing its job. Whether that deserves an alert is decided by the `may exit` and `intentional`
    /// rules, not here.
    pub fn is_running(&self) -> bool {
        self.state.eq_ignore_ascii_case("running")
    }
}

/// What Portainer told us, as distinguishable answers.
///
/// They are separate because they are separate *problems*, and because collapsing them is how "no
/// containers" gets reported for a machine that has six. Every one of these occurred on a real
/// install inside one afternoon.
#[derive(Debug, Clone, PartialEq)]
pub enum Fetch {
    /// Portainer answered and listed its containers.
    Listing(Vec<Container>),
    /// Reachable, authenticated, but no environment has been created.
    NoEnvironment,
    /// Reachable and authenticated, but Portainer cannot read Docker's socket.
    SocketUnreadable,
    /// Portainer refused the key.
    KeyRefused,
    /// Nothing answered.
    Unreachable(String),
    /// Something else; the sentence is Portainer's own rather than one we invented.
    Refused(String),
}

impl Fetch {
    pub fn containers(&self) -> &[Container] {
        match self {
            Fetch::Listing(c) => c,
            _ => &[],
        }
    }

    /// `(total, running)` — the numbers the card shows when it is healthy.
    pub fn summary(&self) -> (usize, usize) {
        match self {
            Fetch::Listing(c) => (c.len(), c.iter().filter(|x| x.is_running()).count()),
            _ => (0, 0),
        }
    }

    /// The state the Portainer card itself carries, and the sentence under it.
    pub fn card(&self) -> (&'static str, String) {
        match self {
            Fetch::Listing(_) => {
                let (total, running) = self.summary();
                let plural = if total == 1 { "container" } else { "containers" };
                ("up", format!("{total} {plural}, {running} running"))
            }
            Fetch::NoEnvironment => (
                "unavailable",
                "Portainer has no environment set up".to_string(),
            ),
            Fetch::SocketUnreadable => (
                "unavailable",
                "Portainer cannot read Docker's socket".to_string(),
            ),
            Fetch::KeyRefused => ("unavailable", "Portainer refused the key".to_string()),
            Fetch::Unreachable(e) => ("down", format!("no answer from Portainer: {e}")),
            Fetch::Refused(e) => ("unavailable", e.clone()),
        }
    }
}

static CACHE: Mutex<Option<(String, Instant, Fetch)>> = Mutex::new(None);

fn agent() -> ureq::Agent {
    agent_with(Duration::from_secs(6))
}

fn agent_with(timeout: Duration) -> ureq::Agent {
    let tls = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(std::sync::Arc::new(AcceptAny))
        .with_no_client_auth();
    ureq::AgentBuilder::new()
        .timeout(timeout)
        .tls_config(std::sync::Arc::new(tls))
        .build()
}

/// A homelab Portainer is served with a self-signed certificate, so verifying it would make every
/// correct install read as broken. The key is what proves the caller here, not the certificate.
#[derive(Debug)]
struct AcceptAny;

impl rustls::client::danger::ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls_pki_types::CertificateDer<'_>,
        _intermediates: &[rustls_pki_types::CertificateDer<'_>],
        _server_name: &rustls_pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls_pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls_pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls_pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::RSA_PKCS1_SHA256,
            rustls::SignatureScheme::RSA_PKCS1_SHA384,
            rustls::SignatureScheme::RSA_PKCS1_SHA512,
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::ECDSA_NISTP384_SHA384,
            rustls::SignatureScheme::RSA_PSS_SHA256,
            rustls::SignatureScheme::RSA_PSS_SHA384,
            rustls::SignatureScheme::RSA_PSS_SHA512,
            rustls::SignatureScheme::ED25519,
        ]
    }
}

/// A GET with the key, keeping the status and body of a failure instead of discarding them.
fn get(agent: &ureq::Agent, url: &str, token: &str) -> Result<String, (u16, String)> {
    match agent
        .get(url)
        .set("X-API-Key", token)
        .set("Accept", "application/json")
        .call()
    {
        Ok(resp) => Ok(resp.into_string().unwrap_or_default()),
        Err(ureq::Error::Status(code, resp)) => Err((code, resp.into_string().unwrap_or_default())),
        Err(e) => Err((0, e.to_string())),
    }
}

/// Classify a failure into the answer it actually is.
fn classify(code: u16, body: &str) -> Fetch {
    let lower = body.to_ascii_lowercase();
    if code == 0 {
        return Fetch::Unreachable(body.to_string());
    }
    if code == 401 || code == 403 {
        return Fetch::KeyRefused;
    }
    if code == 404 || lower.contains("unable to find an environment") {
        return Fetch::NoEnvironment;
    }
    if lower.contains("docker.sock")
        || lower.contains("permission denied")
        || lower.contains("cannot connect to the docker daemon")
        || lower.contains("is the docker daemon running")
    {
        return Fetch::SocketUnreadable;
    }
    // Portainer's own sentence, trimmed: better an honest "it said this" than a state we invented.
    let trimmed = body.trim();
    if trimmed.is_empty() {
        Fetch::Refused(format!("Portainer answered HTTP {code}"))
    } else {
        Fetch::Refused(trimmed.chars().take(160).collect())
    }
}

/// Every container Portainer knows about.
pub fn fetch(base: &str, token: &str) -> Fetch {
    let key = format!("{base}\u{1}{}", token.len());
    if let Ok(guard) = CACHE.lock() {
        if let Some((k, at, cached)) = guard.as_ref() {
            if k == &key && at.elapsed() < TTL {
                return cached.clone();
            }
        }
    }
    let answer = fetch_uncached(base, token);
    if let Ok(mut guard) = CACHE.lock() {
        *guard = Some((key, Instant::now(), answer.clone()));
    }
    answer
}

fn fetch_uncached(base: &str, token: &str) -> Fetch {
    if token.trim().is_empty() {
        return Fetch::Refused("no Portainer key is configured".into());
    }
    let agent = agent();

    let endpoints = match get(&agent, &format!("{base}/api/endpoints"), token) {
        Ok(body) => body,
        Err((code, body)) => return classify(code, &body),
    };
    let parsed: serde_json::Value = match serde_json::from_str(&endpoints) {
        Ok(v) => v,
        Err(e) => return Fetch::Refused(format!("Portainer sent no JSON: {e}")),
    };
    let list = match parsed.as_array() {
        Some(a) => a,
        None => return Fetch::Refused("Portainer sent no endpoint list".into()),
    };
    if list.is_empty() {
        // Reachable, authenticated, and genuinely has no environment. A 404 from a container call
        // would say the same thing; this is the cheaper way to learn it.
        return Fetch::NoEnvironment;
    }
    let endpoint = match list
        .first()
        .and_then(|e| e.get("Id"))
        .and_then(|v| v.as_i64())
    {
        Some(id) => id,
        None => return Fetch::Refused("no Portainer endpoint is configured".into()),
    };

    let body = match get(
        &agent,
        &format!("{base}/api/endpoints/{endpoint}/docker/containers/json?all=1"),
        token,
    ) {
        Ok(b) => b,
        Err((code, b)) => return classify(code, &b),
    };
    let all: serde_json::Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => return Fetch::Refused(format!("Portainer sent no JSON: {e}")),
    };

    let mut out = Vec::new();
    for c in all.as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
        let name = c
            .get("Names")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim_start_matches('/')
            .to_string();
        if name.is_empty() {
            continue;
        }
        out.push(Container {
            id: c
                .get("Id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            name,
            image: c
                .get("Image")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            state: c
                .get("State")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string(),
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Fetch::Listing(out)
}

/// How long Docker waits between SIGTERM and SIGKILL. Docker's default is 10 seconds, which is not
/// enough for a database under load, and `stop` escalates to SIGKILL when it elapses — so the grace
/// is the difference between a clean shutdown and an unplanned one.
pub const GRACE_SECONDS: u32 = 30;

/// Placeholder for the endpoint id, substituted once it has been read from the API.
const ENDPOINT_SLOT: &str = "{endpoint}";

/// Start, stop or restart one container, through Portainer's proxy to the Docker daemon.
///
/// There is no `kill`: `stop` already ends in a SIGKILL when the grace period runs out, so a separate
/// verb would offer no capability — only a way to skip the grace period.
pub fn action(base: &str, token: &str, container: &str, action: &str, grace: u32) -> Result<(), String> {
    if token.trim().is_empty() {
        return Err("no Portainer key is configured".into());
    }
    // A stop waits for the container to finish shutting down, and Portainer holds the request open
    // while Docker does. With a six-second client timeout the request died first, the card reported
    // a network error, and the action had already happened — a failure message for a success.
    let agent = agent_with(Duration::from_secs(u64::from(grace) + 15));
    let endpoints = get(&agent, &format!("{base}/api/endpoints"), token)
        .map_err(|(code, b)| format!("Portainer answered {code}: {b}"))?;
    let parsed: serde_json::Value =
        serde_json::from_str(&endpoints).map_err(|e| format!("Portainer sent no JSON: {e}"))?;
    let id = parsed
        .as_array()
        .and_then(|a| a.first())
        .and_then(|e| e.get("Id"))
        .and_then(|v| v.as_i64())
        .ok_or_else(|| "Portainer has no environment set up".to_string())?;

    let tail = match action {
        "start" => format!("/docker/containers/{}/start", enc(container)),
        "stop" => format!("/docker/containers/{}/stop?t={grace}", enc(container)),
        "restart" => format!("/docker/containers/{}/restart?t={grace}", enc(container)),
        other => return Err(format!("unknown action: {other}")),
    };
    let url = format!("{base}/api/endpoints/{id}{tail}");

    match agent.post(&url).set("X-API-Key", token).call() {
        // 204 is Docker's normal answer to all three verbs; 304 means "already in that state".
        Ok(_) => Ok(()),
        Err(ureq::Error::Status(304, _)) => Ok(()),
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_string().unwrap_or_default();
            Err(format!("Portainer answered {code}: {}", body.trim().chars().take(160).collect::<String>()))
        }
        Err(e) => {
            // The request may have died after Docker had already accepted it — a stop that takes
            // longer than the client is willing to wait looks exactly like a failure, and isn't.
            // Ask the container what it is doing now and let that decide.
            if reached(base, token, container, action) {
                Ok(())
            } else {
                Err(e.to_string())
            }
        }
    }
}

/// Whether the container is in the state this action was asking for.
fn reached(base: &str, token: &str, container: &str, action: &str) -> bool {
    // The listing is cached for eight seconds for the poller's benefit; a question about what just
    // happened must not be answered from that cache.
    forget();
    let Fetch::Listing(list) = fetch(base, token) else {
        return false;
    };
    let Some(c) = list.iter().find(|c| c.name == container) else {
        return false;
    };
    match action {
        // A restart is "running" again, and Docker reports `restarting` while it is on its way there.
        "start" | "restart" => c.is_running() || c.state.eq_ignore_ascii_case("restarting"),
        "stop" => !c.is_running(),
        _ => false,
    }
}

/// Drop the listing cache. Used after an action, where the previous answer is the one we are trying
/// to replace.
pub fn forget() {
    if let Ok(mut guard) = CACHE.lock() {
        *guard = None;
    }
}

/// Percent-encode only what a container name could contain that would break a path. Docker names are
/// `[a-zA-Z0-9][a-zA-Z0-9_.-]*`, so this changes nothing in practice — but a name is operator data.
fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The API key, from the file the config points at. A key in the config file itself would be a
/// secret in a file that gets committed.
pub fn read_token(path: &std::path::Path) -> Result<String, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read the Portainer key at {}: {e}", path.display()))?;
    let token = raw.trim().to_string();
    if token.is_empty() {
        return Err(format!("the Portainer key file {} is empty", path.display()));
    }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(name: &str, state: &str) -> Container {
        Container {
            id: name.to_string(),
            name: name.to_string(),
            image: "img".into(),
            state: state.into(),
        }
    }

    #[test]
    fn running_is_the_only_healthy_state() {
        assert!(c("a", "running").is_running());
        assert!(c("a", "Running").is_running());
        assert!(!c("a", "paused").is_running());
        assert!(!c("a", "exited").is_running());
    }

    #[test]
    fn a_listing_reads_as_a_count_on_the_card() {
        let f = Fetch::Listing(vec![c("a", "running"), c("b", "exited")]);
        assert_eq!(f.card(), ("up", "2 containers, 1 running".to_string()));
    }

    #[test]
    fn one_container_is_not_containers() {
        assert_eq!(
            Fetch::Listing(vec![c("a", "running")]).card().1,
            "1 container, 1 running"
        );
    }

    #[test]
    fn every_answer_says_something_different() {
        let seen: Vec<String> = [
            Fetch::Listing(vec![]),
            Fetch::NoEnvironment,
            Fetch::SocketUnreadable,
            Fetch::KeyRefused,
            Fetch::Unreachable("timed out".into()),
        ]
        .iter()
        .map(|f| f.card().1)
        .collect();
        let unique: std::collections::HashSet<&String> = seen.iter().collect();
        assert_eq!(unique.len(), 5, "each state must read differently: {seen:?}");
    }

    #[test]
    fn the_failures_are_told_apart() {
        assert_eq!(classify(401, ""), Fetch::KeyRefused);
        assert_eq!(classify(403, ""), Fetch::KeyRefused);
        assert_eq!(
            classify(
                404,
                "{\"message\":\"Unable to find an environment with the specified identifier\"}"
            ),
            Fetch::NoEnvironment
        );
        assert_eq!(
            classify(500, "permission denied while trying to connect to the Docker daemon socket at unix:///var/run/docker.sock"),
            Fetch::SocketUnreadable
        );
        assert!(matches!(classify(0, "connection refused"), Fetch::Unreachable(_)));
        assert!(matches!(classify(500, "something else"), Fetch::Refused(_)));
    }

    #[test]
    fn names_are_encoded_only_when_they_have_to_be() {
        assert_eq!(enc("nomad_mysql"), "nomad_mysql");
        assert_eq!(enc("my.app-1"), "my.app-1");
        assert_eq!(enc("a/b"), "a%2Fb");
    }

    #[test]
    fn an_empty_listing_is_still_up_with_zero_containers() {
        let f = Fetch::Listing(vec![]);
        assert_eq!(f.card(), ("up", "0 containers, 0 running".to_string()));
    }
}
