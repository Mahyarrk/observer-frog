//! The Telegram Bot API calls, kept apart from the chat bookkeeping in `telegram`.
//!
//! Two calls exist: `getMe`, to prove a token works before it is stored, and `getUpdates`, the
//! long poll the head runs to notice a chat messaging the bot. Sending lives in `notify`, beside
//! every other delivery path.

use serde_json::Value;
use std::time::Duration;

fn base(custom: &str) -> String {
    if custom.is_empty() {
        "https://api.telegram.org".to_string()
    } else {
        custom.trim_end_matches('/').to_string()
    }
}

/// Strip the token out of anything that might be logged or returned.
///
/// `ureq` puts the request URL in its error text and the token lives in that URL's path, so this is
/// the difference between "the network failed" and printing a working credential into a log.
pub fn redact(text: &str, token: &str) -> String {
    if token.is_empty() || !text.contains(token) {
        return text.to_string();
    }
    text.replace(token, "<bot token>")
}

/// `getMe`: prove the token identifies a bot, and learn its username so the page can name it.
pub fn get_me(base_url: &str, token: &str) -> Result<crate::telegram::BotIdentity, String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("no token".into());
    }
    let url = format!("{}/bot{}/getMe", base(base_url), token);
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        // Never through a proxy: this is the connection that reports whether the proxy is alive.
        .try_proxy_from_env(false)
        .build();

    match agent.get(&url).call() {
        Ok(resp) => {
            let doc: Value = serde_json::from_str(&resp.into_string().unwrap_or_default())
                .map_err(|e| format!("telegram answered something that is not JSON: {e}"))?;
            let result = doc.get("result").ok_or("no result in the answer")?;
            Ok(crate::telegram::BotIdentity {
                username: result.get("username").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                first_name: result.get("first_name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            })
        }
        Err(ureq::Error::Status(code, _)) => Err(match code {
            401 | 404 => "that token was refused. Check what BotFather gave you.".to_string(),
            _ => format!("telegram refused the token with HTTP {code}"),
        }),
        Err(e) => Err(format!("telegram did not answer: {}", redact(&e.to_string(), token))),
    }
}

/// One `getUpdates` long poll. Returns the raw answer, or a message saying why it failed.
///
/// `offset` must be the id after the last one seen, which is how Telegram knows to stop repeating
/// old messages. `timeout_s` is the server-side wait: with no messages the connection is held open,
/// so a poll costs one request per interval rather than a spin.
pub fn get_updates(base_url: &str, token: &str, offset: i64, timeout_s: u64) -> Result<Value, String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("no token".into());
    }
    let url = format!("{}/bot{}/getUpdates", base(base_url), token);
    let body = serde_json::json!({
        "offset": offset,
        "timeout": timeout_s,
        // Only messages: we have no use for edited messages, callbacks or channel posts.
        "allowed_updates": ["message"],
    });
    let agent = ureq::AgentBuilder::new()
        // Longer than the server-side timeout, so a quiet poll is not mistaken for a dead one.
        .timeout(Duration::from_secs(timeout_s + 15))
        .try_proxy_from_env(false)
        .build();

    match agent
        .post(&url)
        .set("Content-Type", "application/json")
        .send_string(&body.to_string())
    {
        Ok(resp) => serde_json::from_str(&resp.into_string().unwrap_or_default())
            .map_err(|e| format!("telegram answered something that is not JSON: {e}")),
        // 409 means another getUpdates is already running for this bot. Worth naming: the fix is a
        // second head, or a manual call left open in a browser tab.
        Err(ureq::Error::Status(409, _)) => {
            Err("another process is already polling this bot".to_string())
        }
        Err(ureq::Error::Status(code, _)) => Err(match code {
            401 | 404 => "the bot token was refused".to_string(),
            _ => format!("telegram answered HTTP {code}"),
        }),
        Err(e) => Err(format!("telegram did not answer: {}", redact(&e.to_string(), token))),
    }
}

/// `sendMessage`, used for the one reply the bot makes when a chat introduces itself.
pub fn send_message(base_url: &str, token: &str, chat_id: &str, text: &str) -> Result<(), String> {
    let token = token.trim();
    let body = serde_json::json!({ "chat_id": chat_id, "text": text });
    let url = format!("{}/bot{}/sendMessage", base(base_url), token);
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .try_proxy_from_env(false)
        .build();
    match agent
        .post(&url)
        .set("Content-Type", "application/json")
        .send_string(&body.to_string())
    {
        Ok(_) => Ok(()),
        Err(ureq::Error::Status(code, _)) => Err(format!("HTTP {code}")),
        Err(e) => Err(redact(&e.to_string(), token)),
    }
}

/// What a newly-seen chat is told. It names the place to go and nothing else: the chat id is not a
/// credential until the operator ticks it, so the reply must not imply it is already working.
pub fn pending_reply() -> String {
    "This chat is not approved yet.\n\nOpen Observer Frog → Settings → Notifications, and approve \
     the request from this chat. Alerts start once you do."
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transport_error_never_carries_the_token() {
        let secret = "123456789:AAHsecretvalue";
        let leaked = format!("http://x/bot{secret}/getMe: Connection refused");
        let safe = redact(&leaked, secret);
        assert!(!safe.contains(secret), "{safe}");
        assert!(safe.contains("<bot token>"), "{safe}");
        assert_eq!(redact("timed out", secret), "timed out");
    }

    #[test]
    fn the_base_url_defaults_to_public_and_honours_an_override() {
        assert_eq!(base(""), "https://api.telegram.org");
        assert_eq!(base("http://127.0.0.1:8081/"), "http://127.0.0.1:8081");
    }

    #[test]
    fn an_empty_token_is_refused_before_any_request() {
        assert!(get_me("", "  ").is_err());
        assert!(get_updates("", "", 0, 1).is_err());
    }

    #[test]
    fn the_pending_reply_points_at_settings_and_promises_nothing() {
        let r = pending_reply();
        assert!(r.contains("Settings"));
        assert!(r.contains("not approved"));
    }
}
