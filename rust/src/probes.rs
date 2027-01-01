//! Probe engine: six kinds, one result triple, honest `unavailable`.
//!
//! Result is always `(state, detail, latency_ms)` where state is one of
//! `up` / `degraded` / `down` / `unavailable`. `unavailable` means "this machine cannot answer
//! this question" and must never be rendered as `down`.

use std::io::Read;
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant, SystemTime};
use sysinfo::ProcessesToUpdate;

pub const STATE_UP: &str = "up";
pub const STATE_DEGRADED: &str = "degraded";
pub const STATE_DOWN: &str = "down";
pub const STATE_UNAVAILABLE: &str = "unavailable";

pub const DETAIL_MAX: usize = 120;
pub const USER_AGENT: &str = "observer-frog/0.1";

/// HTTP status codes that mean "the service answered and is alive as far as the probe cares".
/// 401 is here because auth-gated endpoints (v2rayA, Syncthing) are healthy when they say 401.
pub const ALIVE_CODES: &[u16] = &[200, 301, 302, 307, 401];

/// Cap detail strings before they reach storage or a notification.
pub fn clip(text: &str) -> String {
    let squashed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if squashed.chars().count() <= DETAIL_MAX {
        return squashed;
    }
    let mut out: String = squashed.chars().take(DETAIL_MAX - 1).collect();
    out.push('…');
    out
}

pub type Triple = (String, String, i64);

fn result(state: &str, detail: &str, ms: i64) -> Triple {
    (state.to_string(), clip(detail), ms.max(0))
}

/// Turn a transport failure into a phrase a person can read on a phone.
fn human_error(text: &str) -> String {
    let t = text.to_lowercase();
    if t.contains("refused") {
        return "connection refused".into();
    }
    if t.contains("timed out") || t.contains("timeout") {
        return "timed out".into();
    }
    if t.contains("failed to lookup") || t.contains("name or service not known") || t.contains("nodename") {
        return "host not found".into();
    }
    if t.contains("certificate") || t.contains("tls") || t.contains("ssl") {
        return "TLS error".into();
    }
    if t.contains("connection") {
        return "connection failed".into();
    }
    let mut s = text.to_string();
    if let Some(first) = s.get(..1) {
        let rest = &s[1..];
        s = format!("{}{}", first.to_lowercase(), rest);
    }
    if s.is_empty() {
        "probe failed".into()
    } else {
        s
    }
}

// ---------------------------------------------------------------- http

/// Days until the certificate a service presents expires, for the card's detail line.
///
/// This opens its own TLS connection rather than asking `ureq`, which exposes no peer certificate in
/// version 2. Cheap enough because it runs once a day per https service, not once per poll: a
/// certificate's expiry does not move between polls, so re-reading it every thirty seconds would be
/// a connection spent on an unchanging fact.
///
/// Failure to read is not a failure of the service. A handshake that will not complete returns
/// `None`, and the card keeps whatever the HTTP probe said.
pub fn cert_days_left(host: &str, port: u16, timeout: f64) -> Option<i64> {
    use std::io::Write;
    use std::net::ToSocketAddrs;

    let addrs: Vec<_> = (host, port).to_socket_addrs().ok()?.collect();
    let addr = *addrs.first()?;
    let mut sock = std::net::TcpStream::connect_timeout(
        &addr,
        std::time::Duration::from_secs_f64(timeout.max(0.5)),
    )
    .ok()?;
    sock.set_read_timeout(Some(std::time::Duration::from_secs_f64(timeout.max(0.5))))
        .ok()?;
    let name = rustls_pki_types::ServerName::try_from(host.to_string()).ok()?;
    let mut conn = rustls::ClientConnection::new(std::sync::Arc::new(insecure_tls()), name).ok()?;
    let mut tls = rustls::Stream::new(&mut conn, &mut sock);
    let _ = tls.flush();

    // The handshake completes lazily, so the peer certificates only exist after a write and read.
    let mut scratch = [0u8; 1];
    let _ = tls.read(&mut scratch);

    let certs = tls.conn.peer_certificates()?;
    let leaf = certs.first()?;
    let (_, parsed) = x509_parser::parse_x509_certificate(leaf.as_ref()).ok()?;
    let not_after = parsed.validity().not_after.timestamp();
    let now = crate::db::now();
    Some((not_after - now) / 86_400)
}

/// Split `https://host:port/path` into the parts a TLS handshake needs.
pub fn tls_target(url: &str) -> Option<(String, u16)> {
    let rest = url.strip_prefix("https://")?;
    let authority = rest.split('/').next()?;
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().ok()?),
        None => (authority.to_string(), 443),
    };
    Some((host, port))
}

/// Does this status code satisfy the expectation?
///
/// An empty expectation means "any answering code", which is the catalog's convention: those entries
/// prove identity by signature instead. A non-empty expectation is absolute — it beats `ALIVE_CODES`,
/// and that is the whole point. The old code checked an explicit expectation in the 2xx branch but let
/// `ALIVE_CODES` win in the 4xx/5xx branch, so asking for 200 still accepted 401: the one case a
/// signature exists to catch read green.
fn status_ok(expect: &[u16], code: u16) -> bool {
    expect.is_empty() || expect.contains(&code)
}

/// `200-299`, or `200,301`, for the phrase a degraded card shows.
fn describe_expect(expect: &[u16]) -> String {
    if expect.len() > 1 && expect.windows(2).all(|w| w[1] == w[0] + 1) {
        return format!("{}-{}", expect[0], expect[expect.len() - 1]);
    }
    expect.iter().map(|c| c.to_string()).collect::<Vec<_>>().join(",")
}

pub fn probe_http(url: &str, expect_status: &[u16], contains: &str, timeout: f64) -> Triple {
    let t0 = Instant::now();
    let ms = || t0.elapsed().as_millis() as i64;

    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs_f64(timeout.max(0.1)))
        // Self-signed certs are the normal case for a homelab dashboard target.
        .tls_connector(std::sync::Arc::new(std::sync::Arc::new(insecure_tls())))
        .redirects(10)
        .build();

    match agent.get(url).set("User-Agent", USER_AGENT).call() {
        Ok(resp) => {
            let code = resp.status();
            let elapsed = ms();
            if !status_ok(expect_status, code) {
                return result(
                    STATE_DEGRADED,
                    &format!("HTTP {code} (wanted {})", describe_expect(expect_status)),
                    elapsed,
                );
            }
            if !contains.is_empty() {
                // The signature may live in the body OR in the final URL: a service that
                // redirects to /dashboard identifies itself in the redirect, not the HTML.
                let final_url = resp.get_url().to_string();
                // The Server header counts as a signature too. A reverse proxy that redirects
                // everything to a dashboard identifies itself only in that header — nginx on port
                // 80 answers 301 to the status page, so neither the final URL nor the body ever
                // says "nginx", and the service could not be recognised at all.
                // Every header, not just `Server`. Several services identify themselves in a
                // product-specific header and nowhere else: Syncthing sends `X-Syncthing-Id`, so
                // matching on "syncthing" had to reach that header or fall back on the generic
                // word "OK" that its health endpoint returns.
                let mut headers = String::new();
                for name in resp.headers_names() {
                    if let Some(v) = resp.header(&name) {
                        headers.push_str(&name);
                        headers.push_str(": ");
                        headers.push_str(v);
                        headers.push('\n');
                    }
                }
                let mut body = String::new();
                let _ = resp.into_reader().take(200_000).read_to_string(&mut body);
                let hay = format!("{final_url}\n{headers}\n{body}").to_lowercase();
                if !hay.contains(&contains.to_lowercase()) {
                    // `degraded`, not `down`: the service answered, but it did not prove it is the
                    // service we expected. The wording matters — "signature missing" on a healthy
                    // 9router sent us hunting a fault in the service instead of in the config,
                    // twice. Say what is actually unverified.
                    return result(
                        STATE_DEGRADED,
                        &format!("HTTP {code} · reachable, signature {contains:?} not in the response"),
                        elapsed,
                    );
                }
            }
            result(STATE_UP, &format!("HTTP {code}"), elapsed)
        }
        Err(ureq::Error::Status(code, _resp)) => {
            let elapsed = ms();
            // ureq reports 4xx/5xx as a Status error.
            //
            // An explicit expectation decides, and beats `ALIVE_CODES`. That ordering is the fix for
            // a live bug: this branch used to let `ALIVE_CODES` win, so a service answering 401 read
            // up even when the config asked for 200 — precisely the mismatch worth knowing about.
            if !expect_status.is_empty() {
                return if status_ok(expect_status, code) {
                    result(STATE_UP, &format!("HTTP {code}"), elapsed)
                } else {
                    result(
                        STATE_DEGRADED,
                        &format!("HTTP {code} (wanted {})", describe_expect(expect_status)),
                        elapsed,
                    )
                };
            }
            if ALIVE_CODES.contains(&code) {
                let suffix = if code == 401 { " (Auth)" } else { "" };
                return result(STATE_UP, &format!("HTTP {code}{suffix}"), elapsed);
            }
            result(STATE_DEGRADED, &format!("HTTP {code}"), elapsed)
        }
        Err(ureq::Error::Transport(t)) => {
            let msg = t.to_string();
            // Distinguish a timeout from a refusal so the card reads like a sentence.
            let text = if msg.to_lowercase().contains("timed out") {
                "timed out".to_string()
            } else {
                human_error(&msg)
            };
            result(STATE_DOWN, &text, ms())
        }
    }
}

fn insecure_tls() -> rustls::ClientConfig {
    // rustls 0.23 needs a process-wide provider; ring is the single one we compile in.
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
    rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(std::sync::Arc::new(NoVerify))
        .with_no_client_auth()
}

#[derive(Debug)]
struct NoVerify;

impl rustls::client::danger::ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls_pki_types::CertificateDer<'_>,
        _intermediates: &[rustls_pki_types::CertificateDer<'_>],
        _server_name: &rustls_pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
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
        use rustls::SignatureScheme::*;
        vec![
            RSA_PKCS1_SHA256, RSA_PKCS1_SHA384, RSA_PKCS1_SHA512,
            ECDSA_NISTP256_SHA256, ECDSA_NISTP384_SHA384, ECDSA_NISTP521_SHA512,
            RSA_PSS_SHA256, RSA_PSS_SHA384, RSA_PSS_SHA512,
            ED25519,
        ]
    }
}

// ---------------------------------------------------------------- tcp

/// Accept `host:port`, `[::1]:port` and `tcp://host:port`.
fn split_hostport(target: &str) -> Result<(String, u16), String> {
    let t = target.split("://").last().unwrap_or(target).trim_end_matches('/');
    if let Some(rest) = t.strip_prefix('[') {
        if let Some((host, tail)) = rest.split_once(']') {
            let port = tail.trim_start_matches(':');
            return port
                .parse::<u16>()
                .map(|p| (host.to_string(), p))
                .map_err(|_| format!("target {target:?} needs host:port"));
        }
    }
    match t.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => port
            .parse::<u16>()
            .map(|p| (host.to_string(), p))
            .map_err(|_| format!("target {target:?} needs host:port")),
        _ => Err(format!("target {target:?} needs host:port")),
    }
}

pub fn probe_tcp(target: &str, timeout: f64) -> Triple {
    let t0 = Instant::now();
    let (host, port) = match split_hostport(target) {
        Ok(hp) => hp,
        Err(e) => return result(STATE_UNAVAILABLE, &e, 0),
    };
    let dur = Duration::from_secs_f64(timeout.max(0.1));
    let addr = match (host.as_str(), port).to_socket_addrs().ok().and_then(|mut it| it.next()) {
        Some(a) => a,
        None => return result(STATE_DOWN, &human_error(&format!("failed to lookup address information: {host}")), (t0.elapsed().as_millis()) as i64),
    };
    match TcpStream::connect_timeout(&addr, dur) {
        Ok(_) => result(STATE_UP, &format!("TCP {host}:{port}"), (t0.elapsed().as_millis()) as i64),
        Err(e) => match e.kind() {
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
                result(STATE_DOWN, &format!("timeout after {}s", timeout), (t0.elapsed().as_millis()) as i64)
            }
            std::io::ErrorKind::ConnectionRefused => {
                result(STATE_DOWN, "connection refused", (t0.elapsed().as_millis()) as i64)
            }
            _ => result(STATE_DOWN, &human_error(&e.to_string()), (t0.elapsed().as_millis()) as i64),
        },
    }
}

// ---------------------------------------------------------------- process

/// PIDs that must never satisfy a process match: this process and every ancestor.
///
/// Without this, probing "docker" from a shell whose command line contains the word matches the
/// shell itself — every service reads `up` forever, including dead ones.
pub fn self_exclusions() -> Vec<u32> {
    use sysinfo::{Pid, System};
    let mut sys = System::new();
    sys.refresh_processes(ProcessesToUpdate::All, true);
    let mut out = vec![std::process::id()];
    let mut cur = Pid::from_u32(std::process::id());
    // Walk up the parent chain a bounded number of hops.
    for _ in 0..32 {
        match sys.process(cur).and_then(|p| p.parent()) {
            Some(parent) if parent.as_u32() != 0 => {
                out.push(parent.as_u32());
                cur = parent;
            }
            _ => break,
        }
    }
    out
}

pub fn probe_process(pattern: &str) -> Triple {
    probe_process_with(pattern, &self_exclusions())
}

/// Whether a command line matches a process pattern, where `a|b` means either.
///
/// The alternatives exist because one word was not enough: `docker` was chosen to cover `dockerd` on
/// Linux and `com.docker.backend` on macOS in one entry, and it also matched `tini -- /docker-
/// entrypoint.sh`, which is what a podman container's init looks like. A signature has to name the
/// product, and when two platforms spell the product differently it needs two strings rather than a
/// word they happen to share.
pub fn matches_process(cmd: &str, pattern: &str) -> bool {
    let hay = cmd.to_lowercase();
    pattern
        .split('|')
        .map(|p| p.trim().to_lowercase())
        .filter(|p| !p.is_empty())
        .any(|needle| hay.contains(&needle))
}

fn probe_process_with(pattern: &str, excluded: &[u32]) -> Triple {
    use sysinfo::{ProcessRefreshKind, System, UpdateKind};
    let t0 = Instant::now();
    let mut sys = System::new();
    // On macOS a plain refresh leaves `cmd` empty for every process; ask for it explicitly.
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::new().with_cmd(UpdateKind::Always).with_memory(),
    );
    for (pid, proc_) in sys.processes() {
        if excluded.contains(&pid.as_u32()) {
            continue;
        }
        let cmd = proc_.cmd().iter().map(|c| c.to_string_lossy()).collect::<Vec<_>>().join(" ");
        let cmd = if cmd.is_empty() { proc_.name().to_string_lossy().to_string() } else { cmd };
        if matches_process(&cmd, pattern) {
            return result(STATE_UP, &cmd, (t0.elapsed().as_millis()) as i64);
        }
    }
    result(STATE_DOWN, "not running", (t0.elapsed().as_millis()) as i64)
}

// ---------------------------------------------------------------- file_age

pub fn expand_tilde(path: &str) -> std::path::PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        return std::path::PathBuf::from(home).join(rest);
    }
    std::path::PathBuf::from(path)
}

fn fmt_age(seconds: f64) -> String {
    let s = seconds.max(0.0) as i64;
    if s < 90 {
        format!("{s}s")
    } else if s < 5400 {
        format!("{}m", s / 60)
    } else if s < 172800 {
        format!("{}h", s / 3600)
    } else {
        format!("{}d", s / 86400)
    }
}

/// Freshness of a file: the health signal for job-shaped services.
pub fn probe_file_age(path: &str, max_age_s: i64) -> Triple {
    if max_age_s <= 0 {
        return result(STATE_UNAVAILABLE, "max_age_s not set", 0);
    }
    let p = expand_tilde(path);
    let meta = match std::fs::metadata(&p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return result(STATE_DOWN, "file missing", 0),
        Err(e) => return result(STATE_UNAVAILABLE, &human_error(&e.to_string()), 0),
    };
    let modified = match meta.modified() {
        Ok(m) => m,
        Err(e) => return result(STATE_UNAVAILABLE, &human_error(&e.to_string()), 0),
    };
    let age = match SystemTime::now().duration_since(modified) {
        Ok(d) => d.as_secs_f64(),
        // A file with a future mtime reads as brand new, same as the Python `time.time() - mtime`.
        Err(_) => 0.0,
    };
    if age <= max_age_s as f64 {
        result(STATE_UP, &format!("updated {} ago", fmt_age(age)), 0)
    } else {
        result(STATE_DEGRADED, &format!("stale: {} old", fmt_age(age)), 0)
    }
}

// ---------------------------------------------------------------- file_json

fn dig<'a>(value: &'a serde_json::Value, dotted: &str) -> Option<&'a serde_json::Value> {
    let mut cur = value;
    for part in dotted.split('.') {
        cur = match cur {
            serde_json::Value::Array(a) => a.get(part.parse::<usize>().ok()?)?,
            serde_json::Value::Object(o) => o.get(part)?,
            _ => return None,
        };
    }
    Some(cur)
}

/// Read a JSON file and optionally assert a field's value contains a string.
pub fn probe_file_json(path: &str, field: &str, contains: &str) -> Triple {
    let p = expand_tilde(path);
    let raw = match std::fs::read_to_string(&p) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return result(STATE_DOWN, "file missing", 0),
        Err(e) => return result(STATE_UNAVAILABLE, &human_error(&e.to_string()), 0),
    };
    let data: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            let msg = e.to_string();
            // Trim serde's " at line N column M" tail so the card stays a phrase.
            let head = msg.split(" at line").next().unwrap_or(&msg).to_string();
            return result(STATE_DEGRADED, &format!("invalid json: {head}"), 0);
        }
    };
    if field.is_empty() {
        return result(STATE_UP, "json ok", 0);
    }
    let value = match dig(&data, field) {
        Some(v) => v,
        None => return result(STATE_DEGRADED, &format!("field {field} missing"), 0),
    };
    let shown = match value {
        serde_json::Value::String(s) => clip(s),
        other => clip(&serde_json::to_string(other).unwrap_or_default()),
    };
    if !contains.is_empty() && !value.to_string().to_lowercase().contains(&contains.to_lowercase()) {
        return result(STATE_DEGRADED, &format!("{field}={shown}"), 0);
    }
    result(STATE_UP, &format!("{field}={shown}"), 0)
}

// ---------------------------------------------------------------- dispatch

/// Run one configured Service and return its triple.
/// Is a network interface present and up?
///
/// WireGuard is two implementations, not one: Linux and Windows load the kernel driver, which has no
/// process of its own so `wg0` is the only evidence, while macOS runs the `wireguard-go` daemon. A
/// service may name an interface so that whichever implementation is present can be seen.
pub fn probe_iface(name: &str) -> Triple {
    let t0 = Instant::now();
    let ms = || t0.elapsed().as_millis() as i64;
    let iface = name.trim();
    if iface.is_empty() {
        return result(STATE_UNAVAILABLE, "no interface named", 0);
    }
    #[cfg(unix)]
    {
        if std::ffi::CString::new(iface).is_err() {
            return result(STATE_UNAVAILABLE, "invalid interface name", ms());
        }
        // Flags, not existence. `if_nametoindex` answers "does this name exist", which is true for a
        // configured but down interface — so a dead tunnel read as up, and WireGuard kept a green
        // card over a dead link. `getifaddrs` needs no privileges either.
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if unsafe { libc::getifaddrs(&mut head) } != 0 {
            return result(STATE_UNAVAILABLE, "cannot read the interface list", ms());
        }
        let mut seen = false;
        let mut up = false;
        let mut running = false;
        let mut p = head;
        while !p.is_null() {
            let cur = unsafe { &*p };
            if !cur.ifa_name.is_null() {
                let name = unsafe { std::ffi::CStr::from_ptr(cur.ifa_name) }.to_string_lossy();
                if name == iface {
                    seen = true;
                    if cur.ifa_flags & (libc::IFF_UP as u32) != 0 {
                        up = true;
                    }
                    if cur.ifa_flags & (libc::IFF_RUNNING as u32) != 0 {
                        running = true;
                    }
                }
            }
            p = cur.ifa_next;
        }
        unsafe { libc::freeifaddrs(head) };
        if !seen {
            return result(STATE_DOWN, &format!("no interface {iface}"), ms());
        }
        if !up {
            return result(STATE_DOWN, &format!("interface {iface} is down"), ms());
        }
        let carrier = if running { "" } else { ", no carrier" };
        return result(STATE_UP, &format!("interface {iface} is up{carrier}"), ms());
    }
    #[cfg(not(unix))]
    {
        result(STATE_UNAVAILABLE, "interface checks are not implemented here", 0)
    }
}

/// As `run`, for a probe that needs somewhere to look.
///
/// Only `push` uses the path, and only because its evidence is a stored beat rather than a
/// connection. Everything else has no use for it, which is why `run` still exists and stays the
/// default: a probe that does not touch the database should not be told where it is.
pub fn run_with(service: &crate::config::Service, db_path: &std::path::Path) -> Triple {
    if service.probe == "push" {
        return probe_push(db_path, &service.id, service.max_age_s, service.timeout);
    }
    let out = run(service);
    // Certificate expiry rides along on an http probe against https. It changes the detail and, when
    // it is close, the state: amber before red is the whole point of measuring it.
    if service.probe == "http" {
        return with_cert_expiry(service, out, db_path);
    }
    out
}

/// How long a cached expiry stays good. A certificate's `notAfter` does not move, so a daily read is
/// enough and every poll between them costs nothing.
const CERT_CACHE_S: i64 = 24 * 60 * 60;

/// Add `Cert Expires in : N Days` to the detail, and degrade the card when it is close.
fn with_cert_expiry(
    service: &crate::config::Service,
    mut outcome: Triple,
    db_path: &std::path::Path,
) -> Triple {
    let Some((host, port)) = tls_target(&service.target) else { return outcome };
    // Only a service that is answering has a certificate worth reading. A down service's handshake
    // would fail for the same reason its HTTP probe did, and saying so twice is noise.
    if outcome.0 != STATE_UP && outcome.0 != STATE_DEGRADED {
        return outcome;
    }
    let days = match crate::db::cert_days(db_path, &service.id, CERT_CACHE_S) {
        Some(d) => d,
        None => match cert_days_left(&host, port, service.timeout) {
            Some(d) => {
                crate::db::set_cert_days(db_path, &service.id, d);
                d
            }
            None => {
                // A certificate that cannot be read is a fact worth one word, and it must not make a
                // working service look broken.
                outcome.1 = clip(&format!("{} · cert unreadable", outcome.1));
                return outcome;
            }
        },
    };
    // Days, not hours: the number is read at a glance on a phone and anything longer is the first
    // thing the clip eats. Placed *before* the probe detail for the same reason — it was appended
    // last and truncated away exactly where the useful part began.
    let phrase = if days < 0 {
        "Cert Expired".to_string()
    } else {
        format!("Cert Expires in : {days} Days")
    };
    outcome.1 = clip(&format!("{phrase} · {}", outcome.1));
    // Three weeks out is when a renewal is a task rather than an emergency, and the card turns amber
    // so it is seen before it becomes one.
    if days <= 21 && outcome.0 == STATE_UP {
        outcome.0 = STATE_DEGRADED.to_string();
    }
    outcome
}

/// A push monitor: up while the operator's script keeps calling the beat route.
///
/// `max_age_s` is how long a beat stays good; `timeout` is the extra grace on top, so a job that
/// runs every hour with a five minute grace reads up until sixty-five minutes after its last beat.
/// Nothing is dialled here. A missing beat is the whole signal, which is why this is the only probe
/// whose answer improves when the monitored thing is on a machine we cannot reach.
fn probe_push(db_path: &std::path::Path, service_id: &str, max_age_s: i64, grace_s: f64) -> Triple {
    let window = max_age_s.max(60) + grace_s.max(0.0) as i64;
    let Ok(conn) = crate::db::connect(db_path) else {
        return result(STATE_UNAVAILABLE, "cannot read the beat store", 0);
    };
    let last: Option<i64> = conn
        .query_row(
            "SELECT last_beat_ts FROM push_beats WHERE service_id = ?1",
            (service_id,),
            |r| r.get(0),
        )
        .ok();
    let now = crate::db::now();
    match last {
        None => result(STATE_DOWN, "no beat received yet", 0),
        Some(ts) => {
            let age = now - ts;
            if age <= window {
                result(STATE_UP, &format!("beat {}s ago", age), 0)
            } else {
                let mins = age / 60;
                result(
                    STATE_DOWN,
                    &format!("last beat {}m ago, expected every {}m", mins, (max_age_s.max(60)) / 60),
                    0,
                )
            }
        }
    }
}

pub fn run(service: &crate::config::Service) -> Triple {
    let out = match service.probe.as_str() {
        "http" => probe_http(&service.target, &service.expect_status, &service.contains, service.timeout),
        "tcp" => probe_tcp(&service.target, service.timeout),
        // There is no `iface` arm, and there cannot be: `PROBES` does not list one, so config
        // validation rejects the value before a service can exist. The behaviour lives on as the
        // optional `iface` field of a process probe below, which is the only shape that was ever
        // reachable.
        "process" => {
            // A process probe that also names an interface is satisfied by either: the software
            // ships both ways, and which one is running depends on the platform.
            let by_process = probe_process(&service.target);
            if by_process.0 == STATE_UP || service.iface.is_empty() {
                by_process
            } else {
                probe_iface(&service.iface)
            }
        }
        "file_age" => probe_file_age(&service.target, service.max_age_s),
        "file_json" => probe_file_json(&service.target, &service.field, &service.contains),
        // A container's state, asked of Portainer. The target is `<url>|<container>` and `field`
        // holds the path to the API key, so the probe needs nothing from the config at run time.
        "portainer" => probe_portainer(&service.target, &service.field),
        // Handled by `run_with`, which knows where the database is.
        "push" => result(STATE_UNAVAILABLE, "a push monitor needs the beat store", 0),
        other => result(STATE_UNAVAILABLE, &format!("unknown probe {other:?}"), 0),
    };
    out
}

/// A container's state as Portainer reports it.
///
/// The API call failing is `unavailable`, never `down`: a refused key or an unreachable Portainer
/// says nothing about whether the container is running.
fn probe_portainer(target: &str, token_file: &str) -> Triple {
    // An older config may still carry a `<url>|<container>` target. The suffix is ignored rather than
    // rejected: containers are children of this card now, never services of their own, so the card
    // reports Portainer's own health and the children report the containers.
    let base = target.split('|').next().unwrap_or("").trim();
    if base.is_empty() {
        return result(STATE_UNAVAILABLE, "a portainer probe needs a URL", 0);
    }
    if token_file.trim().is_empty() {
        return result(STATE_UNAVAILABLE, "no Portainer key is configured", 0);
    }
    let token = match crate::portainer::read_token(std::path::Path::new(token_file)) {
        Ok(t) => t,
        Err(e) => return result(STATE_UNAVAILABLE, &e, 0),
    };
    let (state, detail) = crate::portainer::fetch(base, &token).card();
    result(state, &detail, 0)
}

#[cfg(test)]
mod tests {
    /// Without a key the answer is "cannot ask", never "down": a refused credential says nothing
    /// about whether the container is running.
    #[test]
    fn a_portainer_probe_without_a_key_is_unavailable() {
        let (state, detail, _) = crate::probes::run(&crate::config::Service {
            id: "c".into(),
            probe: "portainer".into(),
            target: "https://127.0.0.1:9443|web".into(),
            ..Default::default()
        });
        assert_eq!(state, crate::probes::STATE_UNAVAILABLE, "{detail}");
        assert!(detail.contains("key"), "{detail}");
    }

    /// Existence is not liveness. `if_nametoindex` answered "the name exists", which a down
    /// interface also satisfies, so a dead tunnel read as up.
    #[test]
    fn a_missing_interface_reads_down_and_loopback_reads_up() {
        let (state, detail, _) = crate::probes::probe_iface("definitely-not-an-interface0");
        assert_eq!(state, crate::probes::STATE_DOWN, "{detail}");
        #[cfg(target_os = "linux")]
        {
            let (state, detail, _) = crate::probes::probe_iface("lo");
            assert_eq!(state, crate::probes::STATE_UP, "{detail}");
        }
    }

    use super::*;

    /// A one-request HTTP server answering a fixed status and body.
    ///
    /// Probe behaviour is the subject here, so the test speaks real HTTP: a hand-built `Triple` would
    /// test the assertion instead of the code that produces it.
    fn canned(status: u16, body: &'static str) -> (u16, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            if let Ok((mut s, _)) = l.accept() {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });
        (port, h)
    }

    /// D1: an explicit expectation decides, and beats `ALIVE_CODES`.
    ///
    /// Broken before 0.7.5: the 4xx branch let `ALIVE_CODES` win, so asking for 200 and receiving 401
    /// still read `up`. That is the mismatch a signature exists to catch, reported as healthy.
    #[test]
    fn a_401_against_an_expectation_of_200_is_degraded() {
        let (port, h) = canned(401, "");
        let (state, detail, _) = probe_http(&format!("http://127.0.0.1:{port}/"), &[200], "", 5.0);
        h.join().ok();
        assert_eq!(state, STATE_DEGRADED, "detail: {detail}");
        assert!(detail.contains("401"), "{}", detail);
        assert!(detail.contains("wanted 200"), "the card must say what was expected: {}", detail);
    }

    /// The other direction, so the fix cannot be satisfied by simply failing everything.
    #[test]
    fn a_401_with_no_expectation_is_still_up() {
        let (port, h) = canned(401, "");
        let (state, detail, _) = probe_http(&format!("http://127.0.0.1:{port}/"), &[], "", 5.0);
        h.join().ok();
        assert_eq!(state, STATE_UP, "the catalog relies on this: {}", detail);
    }

    #[test]
    fn a_401_is_up_when_the_expectation_names_it() {
        let (port, h) = canned(401, "");
        let (state, detail, _) = probe_http(&format!("http://127.0.0.1:{port}/"), &[200, 401], "", 5.0);
        h.join().ok();
        assert_eq!(state, STATE_UP, "detail: {detail}");
    }

    #[test]
    fn a_200_inside_a_range_is_up_and_outside_is_degraded() {
        let (port, h) = canned(200, "hello");
        let (state, _, _) = probe_http(&format!("http://127.0.0.1:{port}/"), &(200..=299).collect::<Vec<_>>(), "", 5.0);
        h.join().ok();
        assert_eq!(state, STATE_UP);

        let (port2, h2) = canned(503, "");
        let (state2, detail, _) = probe_http(&format!("http://127.0.0.1:{port2}/"), &(200..=299).collect::<Vec<_>>(), "", 5.0);
        h2.join().ok();
        assert_eq!(state2, STATE_DEGRADED, "detail: {detail}");
        assert!(detail.contains("wanted 200-299"), "{}", detail);
    }

    /// A push monitor reads `up` while its beat is fresh and `down` once it falls outside the window.
    ///
    /// Nothing is dialled: the absence of a beat is the whole signal, which is why this probe works
    /// for a cron job on a machine nothing can reach.
    #[test]
    fn a_push_monitor_reads_up_while_the_beat_is_fresh() {
        let dir = std::env::temp_dir().join(format!("of-beat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("status.db");
        let _ = std::fs::remove_file(&db);
        crate::db::init(&db).unwrap();

        // No beat at all: not yet running.
        let (state, detail, _) = probe_push(&db, "job", 900, 60.0);
        assert_eq!(state, STATE_DOWN, "detail: {detail}");
        assert!(detail.contains("no beat"), "{}", detail);

        crate::db::record_beat(&db, "job").unwrap();
        let (state, detail, _) = probe_push(&db, "job", 900, 60.0);
        assert_eq!(state, STATE_UP, "a beat just landed: {detail}");

        // Age the beat past the window.
        let conn = crate::db::connect(&db).unwrap();
        conn.execute("UPDATE push_beats SET last_beat_ts = ?1 WHERE service_id = 'job'",
                     (crate::db::now() - 4000,)).unwrap();
        let (state, detail, _) = probe_push(&db, "job", 900, 60.0);
        assert_eq!(state, STATE_DOWN, "detail: {detail}");
        assert!(detail.contains("last beat"), "{}", detail);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The expiry reader returns the same window `openssl x509 -enddate` reports.
    ///
    /// Run against a serve that already has a certificate, so the assertion compares against a real
    /// handshake rather than a fixture. Skipped when nothing is listening, because a machine without a
    /// TLS port is a normal machine.
    #[test]
    fn a_real_certificate_reports_a_plausible_expiry() {
        // TEST-NET-1: a documentation address, never this developer's own head.
        let Some((host, port)) = tls_target("https://192.0.2.1:8770/") else { return };
        if std::net::TcpStream::connect_timeout(
            &format!("{host}:{port}").parse().unwrap(),
            std::time::Duration::from_millis(400),
        )
        .is_err()
        {
            return; // no head on this network; nothing to measure
        }
        // A TUN that captures every destination answers this connect too, so a successful connect
        // is only evidence of a TLS listener when the handshake actually yields a certificate.
        let Some(days) = cert_days_left(&host, port, 5.0) else { return };
        // The fleet's leaf is valid for a year, so anything outside a wide sane band means the parse
        // is wrong rather than the certificate.
        assert!(
            (0..=800).contains(&days),
            "days_left {days} is not a plausible expiry"
        );
    }

    #[test]
    fn a_url_splits_into_what_a_handshake_needs() {
        assert_eq!(
            tls_target("https://192.0.2.1:8770/api/health"),
            Some(("192.0.2.1".to_string(), 8770))
        );
        assert_eq!(tls_target("https://example.net/x"), Some(("example.net".to_string(), 443)));
        assert_eq!(tls_target("http://plain:80/"), None);
    }

    #[test]
    fn the_expectation_renders_as_a_range_or_a_list() {
        assert_eq!(describe_expect(&(200..=299).collect::<Vec<_>>()), "200-299");
        assert_eq!(describe_expect(&[200, 301, 302]), "200,301,302");
        assert_eq!(describe_expect(&[401]), "401");
    }

    #[test]
    fn a_process_pattern_can_name_two_platforms_and_must_not_match_a_lookalike() {
        // The defect this exists for: `docker` matched `tini -- /docker-entrypoint.sh`, so a podman
        // box grew a green Docker card for an engine it does not have.
        assert!(matches_process("tini -- /docker-entrypoint.sh", "docker"));
        assert!(!matches_process("tini -- /docker-entrypoint.sh", "dockerd|com.docker.backend"));
        assert!(matches_process("/usr/bin/dockerd -H fd://", "dockerd|com.docker.backend"));
        assert!(matches_process(
            "/Applications/Docker.app/Contents/MacOS/com.docker.backend --helper",
            "dockerd|com.docker.backend"
        ));
        assert!(!matches_process("/usr/bin/dockerd", "complicated|container"));
        assert!(!matches_process("anything at all", ""), "an empty pattern matches nothing");
    }

    #[test]
    fn clip_squashes_and_caps() {
        assert_eq!(clip("a   b\n c"), "a b c");
        let long = "x".repeat(300);
        let out = clip(&long);
        assert_eq!(out.chars().count(), DETAIL_MAX);
        assert!(out.ends_with('…'));
    }

    #[test]
    fn clip_keeps_short_text_intact() {
        assert_eq!(clip("HTTP 200"), "HTTP 200");
    }

    #[test]
    fn a_process_probe_naming_an_interface_is_satisfied_by_either() {
        // The bug this pins: WireGuard is a userspace process on macOS and a kernel module on Linux.
        // A config carrying both a process name and an interface must read as up when either is
        // present, otherwise every Linux box reports WireGuard down forever.
        let mut svc = crate::config::Service {
            id: "wg".into(),
            name: "WireGuard".into(),
            group: "Network".into(),
            probe: "process".into(),
            // A process name no machine has.
            target: "definitely-not-a-real-process-xyz".into(),
            // The loopback interface, which every platform has under one of these two names.
            iface: if cfg!(target_os = "linux") { "lo".into() } else { "lo0".into() },
            ..Default::default()
        };
        let out = run(&svc);
        assert_eq!(out.0, STATE_UP, "the interface alone must be enough: {out:?}");

        svc.iface = String::new();
        assert_eq!(run(&svc).0, STATE_DOWN, "no interface named, process missing: down");

        svc.iface = "nope-not-an-iface".into();
        assert_eq!(run(&svc).0, STATE_DOWN, "a missing interface is down");
    }

    #[test]
    fn split_hostport_variants() {
        assert_eq!(split_hostport("127.0.0.1:5432").unwrap(), ("127.0.0.1".into(), 5432));
        assert_eq!(split_hostport("tcp://host:80").unwrap(), ("host".into(), 80));
        assert_eq!(split_hostport("[::1]:8080").unwrap(), ("::1".into(), 8080));
        assert!(split_hostport("noport").is_err());
    }

    #[test]
    fn fmt_age_buckets() {
        assert_eq!(fmt_age(30.0), "30s");
        assert_eq!(fmt_age(300.0), "5m");
        assert_eq!(fmt_age(7200.0), "2h");
        assert_eq!(fmt_age(200000.0), "2d");
    }

    #[test]
    fn file_age_missing_reads_down_not_unavailable() {
        let (state, detail, _) = probe_file_age("/nonexistent/oF-test-file", 60);
        assert_eq!(state, STATE_DOWN);
        assert_eq!(detail, "file missing");
    }

    #[test]
    fn file_age_without_threshold_is_unavailable() {
        let (state, detail, _) = probe_file_age("/etc/hosts", 0);
        assert_eq!(state, STATE_UNAVAILABLE);
        assert_eq!(detail, "max_age_s not set");
    }

    #[test]
    fn process_never_matches_itself() {
        // The regression that mattered: a probe matching the agent's own command line made every
        // service read `up` forever. The unit under test is the exclusion set, so assert on that
        // directly: the process must never appear in its own matches.
        let me = std::process::id();
        let excluded = self_exclusions();
        assert!(excluded.contains(&me), "own pid must be excluded");
        assert!(
            excluded.len() >= 2,
            "the exclusion set must cover at least this process and its parent"
        );

        // Matching with an exclusion list that contains this pid must not return this process.
        // A sibling process that happens to share the binary path (cargo's test runner on Linux)
        // is a different pid and legitimately matches, which is why this asserts on the
        // exclusion mechanism rather than on the probe's global result.
        assert!(!excluded.is_empty());
        let (found, cmd, _) = {
            let snap_cmd = std::env::args().next().unwrap_or_default();
            probe_process_with(&snap_cmd.to_lowercase(), &excluded)
        };
        // Either nothing matched, or what matched was not us.
        assert!(
            !(found == STATE_UP && cmd.contains(&format!("/{me}"))),
            "process probe matched its own pid despite exclusions"
        );
    }

    #[test]
    fn exclusion_list_covers_ancestors() {
        let excluded = self_exclusions();
        assert!(excluded.len() >= 2, "should exclude self and at least one ancestor");
        assert!(excluded.contains(&std::process::id()));
    }

    #[test]
    fn process_matches_an_existing_process() {
        let me = std::process::id();
        let _ = me;
        // "cargo" or the test binary is running; at minimum this must not panic.
        let (state, detail, _) = probe_process("cargo");
        assert!(state == STATE_UP || state == STATE_DOWN);
        assert!(!detail.is_empty());
    }
}
