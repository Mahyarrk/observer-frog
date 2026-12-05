//! Container states from Portainer's API.
//!
//! Deliberately not a Docker socket: reading a socket needs the docker group or a privileged
//! container, and this program installs as the operator's own user. Portainer already holds that
//! access, answers over HTTP, and behaves the same on every platform, so this is the cheap door.
//!
//! One call lists every container, so N containers cost one request per refresh rather than N.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a listing is reused. The poller runs a wave every 15 to 60 seconds and may probe a dozen
/// containers in it; this keeps that to one request.
const TTL: Duration = Duration::from_secs(8);

#[derive(Debug, Clone)]
pub struct Container {
    pub name: String,
    pub image: String,
    /// Portainer's own wording: running, exited, created, paused, restarting, dead.
    pub state: String,
}

static CACHE: Mutex<Option<(String, Instant, Vec<Container>)>> = Mutex::new(None);

fn agent() -> ureq::Agent {
    let tls = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(std::sync::Arc::new(AcceptAny))
        .with_no_client_auth();
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(6))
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

fn get_json(agent: &ureq::Agent, url: &str, token: &str) -> Result<serde_json::Value, String> {
    let resp = agent
        .get(url)
        .set("X-API-Key", token)
        .set("Accept", "application/json")
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(code, _) if code == 401 || code == 403 => {
                "Portainer refused the key (401/403); create an access token under My account".to_string()
            }
            ureq::Error::Status(code, _) => format!("Portainer answered {code}"),
            other => format!("cannot reach Portainer: {other}"),
        })?;
    serde_json::from_reader(resp.into_reader()).map_err(|e| format!("Portainer sent no JSON: {e}"))
}

/// Every container Portainer knows about, across its first endpoint.
pub fn containers(base: &str, token: &str) -> Result<Vec<Container>, String> {
    if let Ok(guard) = CACHE.lock() {
        if let Some((key, at, list)) = guard.as_ref() {
            if key == base && at.elapsed() < TTL {
                return Ok(list.clone());
            }
        }
    }

    let agent = agent();
    let endpoints = get_json(&agent, &format!("{base}/api/endpoints"), token)?;
    // Portainer numbers endpoints from 1. The first is the local socket, which is what a single-host
    // install has; more than one would need a choice this version does not offer.
    let endpoint = endpoints
        .as_array()
        .and_then(|a| a.first())
        .and_then(|e| e.get("Id"))
        .and_then(|v| v.as_i64())
        .ok_or_else(|| "no Portainer endpoint is configured".to_string())?;

    let all = get_json(
        &agent,
        &format!("{base}/api/endpoints/{endpoint}/docker/containers/json?all=1"),
        token,
    )?;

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
            name,
            image: c.get("Image").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            state: c.get("State").and_then(|v| v.as_str()).unwrap_or("unknown").to_string(),
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));

    if let Ok(mut guard) = CACHE.lock() {
        *guard = Some((base.to_string(), Instant::now(), out.clone()));
    }
    Ok(out)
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
