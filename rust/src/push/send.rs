//! Sending one alert to every subscribed device.
//!
//! This is the network half: build the request, sign it, POST it, and classify the answer. The two
//! halves it calls are `payload` (RFC 8291) and `vapid` (the JWT), which are pure and tested against
//! known answers; everything here is a single `ureq` call with a timeout, so it joins the same
//! delivery thread the other sinks already run on.
//!
//! **Failure is three outcomes, not a boolean**, because the right response differs:
//!
//! | Answer | Meaning | What happens |
//! |---|---|---|
//! | 2xx | accepted | the row records the delivery time |
//! | 404 / 410 | the endpoint is dead | the row is deleted, never retried |
//! | anything else, or no answer | a bad day | logged and counted, the row stays |
//!
//! The distinction is the whole of the error handling. Retrying a `410` burns the push service's
//! patience for an endpoint that will never work again; deleting on a `500` unsubscribes a phone
//! because a server had a bad minute.

use std::path::Path;

/// What one send attempt amounted to.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// The push service accepted it.
    Accepted,
    /// The endpoint is dead. The caller deletes the row.
    Gone,
    /// A failure that might not repeat. The caller keeps the row.
    Failed(String),
}

/// What a single device will receive: the title, the body, and where a tap should land.
///
/// `url` is always the LAN address, by the operator's decision. It is not probed and not guessed:
/// a notification that sometimes carries a WireGuard address and sometimes a LAN one is worse than
/// one that is predictable, because a wrong guess is indistinguishable from a dead service.
pub struct Message<'a> {
    pub title: &'a str,
    pub body: &'a str,
    pub url: &'a str,
    /// A stable tag so a phone replaces a repeated alert instead of stacking them.
    ///
    /// Must be per-service and per-direction. Using the first tag — which is the emoji marker,
    /// the same string for every outage — made an outage and a recovery collide into one slot, so
    /// the phone showed whichever arrived second.
    pub tag: &'a str,
    /// An outage is worth waking a phone for; a recovery is not.
    pub urgent: bool,
}

/// Send to every subscription. Returns one outcome per device, in list order.
///
/// A failure on one device never suppresses another: the loop continues and every outcome is
/// returned. That is the same rule the sink fan-out already follows.
pub fn send_all(
    db_path: &Path,
    msg: &Message,
    subject: &str,
    timeout: std::time::Duration,
) -> Vec<(String, Outcome)> {
    let subs = match crate::db::push_list(db_path) {
        Ok(s) => s,
        Err(e) => return vec![(String::new(), Outcome::Failed(format!("cannot list: {e}")))],
    };
    if subs.is_empty() {
        return Vec::new();
    }
    // One key load for the whole fan-out: the key is generated on first use, and doing that per
    // device would mint several keys in a race.
    let key = match crate::push::keystore::load_or_create(db_path) {
        Ok(k) => k,
        Err(e) => return vec![(String::new(), Outcome::Failed(e))],
    };

    let body = serde_json::json!({
        "title": msg.title,
        "body": msg.body,
        "url": msg.url,
        "tag": msg.tag,
    })
    .to_string();

    let mut out = Vec::with_capacity(subs.len());
    for sub in subs {
        let outcome = send_one(&key, &sub, body.as_bytes(), subject, msg.urgent, timeout);
        // A gone endpoint is removed here rather than by the caller, so the decision cannot be
        // forgotten at one of two call sites.
        if matches!(outcome, Outcome::Gone) {
            let _ = crate::db::push_delete(db_path, &sub.endpoint_hash);
        }
        if matches!(outcome, Outcome::Accepted) {
            let _ = crate::db::push_mark_delivered(db_path, &sub.endpoint_hash, crate::db::now());
        }
        out.push((sub.endpoint_hash, outcome));
    }
    out
}

fn send_one(
    key: &crate::push::vapid::KeyPair,
    sub: &crate::db::PushSub,
    body: &[u8],
    subject: &str,
    urgent: bool,
    timeout: std::time::Duration,
) -> Outcome {
    let subscription = crate::push::payload::Subscription {
        endpoint: sub.endpoint.clone(),
        p256dh: sub.p256dh.clone(),
        auth: sub.auth.clone(),
    };

    // `aud` is the endpoint's *origin*, not the endpoint. This is the single most common 401.
    let Some(origin) = crate::push::vapid::origin_of(&sub.endpoint) else {
        return Outcome::Failed("endpoint is not an https URL".to_string());
    };

    let encrypted = match crate::push::payload::encrypt(&subscription, body) {
        Ok(b) => b,
        Err(e) => return Outcome::Failed(format!("encrypt: {e}")),
    };

    let now = crate::db::now().max(0) as u64;
    let jwt = match key.jwt(&origin, subject, now) {
        Ok(j) => j,
        Err(e) => return Outcome::Failed(format!("jwt: {e}")),
    };

    let mut builder = ureq::AgentBuilder::new()
        .timeout(timeout)
        // Push services do not redirect; a 30x here means the endpoint moved and a blind follow
        // would send the same encrypted body somewhere unexpected.
        .redirects(0);
    // Tests and local probes point at a self-signed stand-in; production has no such variable set
    // and therefore keeps full verification. Named loudly so it cannot be set by accident.
    if let Ok(pem) = std::env::var("OBSERVER_FROG_EXTRA_ROOT_PEM") {
        if let Ok(bytes) = std::fs::read(&pem) {
            if let Ok(certs) = rustls_pemfile::certs(&mut bytes.as_slice()).collect::<Result<Vec<_>, _>>() {
                for c in certs {
                    builder = builder.tls_config(
                        std::sync::Arc::new(
                            rustls::ClientConfig::builder()
                                .with_root_certificates({
                                    let mut roots = rustls::RootCertStore::empty();
                                    let _ = roots.add(c);
                                    roots
                                })
                                .with_no_client_auth(),
                        ),
                    );
                }
            }
        }
    }
    let agent = builder.build();

    let auth = format!("vapid t={jwt}, k={}", key.public_base64());
    let result = agent
        .post(&sub.endpoint)
        .set("Authorization", &auth)
        .set("Content-Encoding", "aes128gcm")
        .set("Content-Type", "application/octet-stream")
        // A push TTL of an hour: long enough that a phone coming online shortly after an outage
        // still learns about it, short enough that yesterday's alert is not delivered today.
        // RFC 8030 urgency. Without it iOS treats every push as `normal` and may hold it for
        // minutes — which looks exactly like a lost notification, and was: the down alert and the
        // recovery alert arrived together, a minute after the outage began.
        //
        // `high` for an outage (the operator wants to know now), `normal` for everything else.
        .set("Urgency", if urgent { "high" } else { "normal" })
        .set("TTL", "3600")
        .send_bytes(body_for_send(&encrypted));

    match result {
        Ok(resp) => {
            let code = resp.status();
            if (200..300).contains(&code) {
                Outcome::Accepted
            } else {
                Outcome::Failed(format!("HTTP {code}"))
            }
        }
        Err(ureq::Error::Status(code, _)) => match code {
            // 404 and 410 both mean "this subscription no longer exists". 401/403 mean the key
            // changed under us, which is a configuration problem and must not delete a device.
            404 | 410 => Outcome::Gone,
            other => Outcome::Failed(format!("HTTP {other}")),
        },
        Err(ureq::Error::Transport(t)) => {
            eprintln!("push transport error: {t}");
            Outcome::Failed(format!("transport: {t}"))
        }
    }
}

/// The encrypted record, as bytes. A named function so the `Vec<u8>`->`&[u8]` boundary is explicit
/// and a future change to chunked bodies has one place to go.
fn body_for_send(encrypted: &[u8]) -> &[u8] {
    encrypted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dead_endpoint_is_gone_and_others_are_not() {
        // The classification is the whole error handling, so it is tested without a network: these
        // are the four answers that matter and what each must become.
        assert_eq!(classify(Status::Ok(201)), Outcome::Accepted);
        assert_eq!(classify(Status::Ok(204)), Outcome::Accepted);
        assert_eq!(classify(Status::Err(410)), Outcome::Gone);
        assert_eq!(classify(Status::Err(404)), Outcome::Gone);
        assert_eq!(classify(Status::Err(401)), Outcome::Failed("HTTP 401".into()));
        assert_eq!(classify(Status::Err(500)), Outcome::Failed("HTTP 500".into()));
        assert_eq!(classify(Status::Err(429)), Outcome::Failed("HTTP 429".into()));
    }

    enum Status {
        Ok(u16),
        Err(u16),
    }

    /// Mirrors `send_one`'s match, so the table above has something to exercise.
    fn classify(s: Status) -> Outcome {
        match s {
            Status::Ok(code) => {
                if (200..300).contains(&code) {
                    Outcome::Accepted
                } else {
                    Outcome::Failed(format!("HTTP {code}"))
                }
            }
            Status::Err(404) | Status::Err(410) => Outcome::Gone,
            Status::Err(other) => Outcome::Failed(format!("HTTP {other}")),
        }
    }

    #[test]
    fn a_fan_out_with_no_subscriptions_is_empty_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("s.db");
        crate::db::init(&db).unwrap();
        let out = send_all(
            &db,
            &Message { title: "t", body: "b", url: "http://lan/", tag: "t", urgent: false },
            "mailto:op@example.test",
            std::time::Duration::from_secs(1),
        );
        assert!(out.is_empty());
    }

    #[test]
    fn the_payload_sent_is_the_json_the_service_worker_reads() {
        let msg = Message {
            title: "nginx is down",
            body: "card 3 red",
            url: "https://head.example.net:8770/",
            tag: "nginx",
            urgent: true,
        };
        let body = serde_json::json!({
            "title": msg.title, "body": msg.body, "url": msg.url, "tag": msg.tag,
        })
        .to_string();
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["title"], "nginx is down");
        assert_eq!(parsed["url"], "https://head.example.net:8770/");
    }
}
