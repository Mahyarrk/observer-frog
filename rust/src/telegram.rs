//! Telegram: the token lives in the GUI, the bot proves itself by being messaged, and the operator
//! approves the chat like a device.
//!
//! The shape this replaces was worse in a way worth recording. A token in an environment variable
//! and a chat id typed by hand means the operator has to find their own user id — a thing Telegram
//! does not show them — before anything can work. Instead:
//!
//!   1. paste the token in Settings; it is validated with `getMe` before it is stored
//!   2. message the bot from Telegram, any text at all
//!   3. the bot replies with a pointer back to Settings
//!   4. the chat appears in Settings as a pending request, exactly like a machine asking to pair
//!   5. tick to approve or cross to decline
//!
//! Nothing is delivered until step 5. A chat id arriving over the network is not the same as the
//! operator deciding to trust it, which is the same rule the node pairing already follows.

use crate::db;
use rusqlite::Connection;
use std::path::Path;

/// Key in the `settings` table. The token never goes in config.toml: a config file is the thing
/// people copy, diff and paste into issue reports.
pub const TOKEN_KEY: &str = "telegram_token";
/// The bot's own @username, remembered so the settings page can tell the operator who to message.
pub const BOT_KEY: &str = "telegram_bot";

pub const STATUS_PENDING: &str = "pending";
pub const STATUS_APPROVED: &str = "approved";
pub const STATUS_REJECTED: &str = "rejected";

#[derive(Debug, Clone, PartialEq)]
pub struct Chat {
    pub chat_id: String,
    pub username: String,
    pub first_name: String,
    pub requested_ts: i64,
    pub status: String,
}

/// Read a value from the settings table. Empty and absent are both `None`.
pub fn setting(db_path: &Path, key: &str) -> Option<String> {
    let conn = db::connect(db_path).ok()?;
    conn.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| r.get::<_, String>(0))
        .ok()
        .filter(|v: &String| !v.trim().is_empty())
}

pub fn set_setting(db_path: &Path, key: &str, value: &str) -> Result<(), String> {
    let conn: Connection = db::connect(db_path).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        (key, value),
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

pub fn clear_setting(db_path: &Path, key: &str) -> Result<(), String> {
    let conn: Connection = db::connect(db_path).map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM settings WHERE key = ?1", [key])
        .map(|_| ())
        .map_err(|e| e.to_string())
}

pub fn token(db_path: &Path) -> Option<String> {
    setting(db_path, TOKEN_KEY)
}

/// Every chat the operator has approved. This is the delivery list.
pub fn approved(db_path: &Path) -> Vec<String> {
    let Ok(conn) = db::connect(db_path) else { return vec![] };
    let Ok(mut stmt) = conn.prepare(
        "SELECT chat_id FROM telegram_chats WHERE status = ?1 ORDER BY requested_ts",
    ) else {
        return vec![];
    };
    stmt.query_map([STATUS_APPROVED], |r| r.get::<_, String>(0))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

/// Pending and approved chats, for the settings page. Rejected ones are not shown: the operator
/// said no, and a permanent list of declined requests is noise.
pub fn chats(db_path: &Path) -> Vec<Chat> {
    let Ok(conn) = db::connect(db_path) else { return vec![] };
    let Ok(mut stmt) = conn.prepare(
        "SELECT chat_id, username, first_name, requested_ts, status FROM telegram_chats \
         WHERE status <> ?1 ORDER BY requested_ts",
    ) else {
        return vec![];
    };
    stmt.query_map([STATUS_REJECTED], |r| {
        Ok(Chat {
            chat_id: r.get(0)?,
            username: r.get(1)?,
            first_name: r.get(2)?,
            requested_ts: r.get(3)?,
            status: r.get(4)?,
        })
    })
    .map(|rows| rows.flatten().collect())
    .unwrap_or_default()
}

/// Note that this chat messaged the bot.
///
/// A chat already approved stays approved: it is messaging us, not asking for anything, and
/// re-queueing an approved chat would make it disappear from the delivery list until re-ticked.
/// A chat previously declined becomes pending again — they came back, so ask again.
pub fn note_contact(db_path: &Path, chat_id: &str, username: &str, first_name: &str, now: i64) -> Result<bool, String> {
    let conn = db::connect(db_path).map_err(|e| e.to_string())?;
    let existing: Option<String> = conn
        .query_row("SELECT status FROM telegram_chats WHERE chat_id = ?1", [chat_id], |r| r.get(0))
        .ok();

    match existing.as_deref() {
        Some(STATUS_APPROVED) => {
            // Keep the name current; someone may have changed it on Telegram.
            conn.execute(
                "UPDATE telegram_chats SET username = ?2, first_name = ?3 WHERE chat_id = ?1",
                (chat_id, username, first_name),
            )
            .map_err(|e| e.to_string())?;
            Ok(false)
        }
        Some(STATUS_PENDING) => {
            conn.execute(
                "UPDATE telegram_chats SET username = ?2, first_name = ?3 WHERE chat_id = ?1",
                (chat_id, username, first_name),
            )
            .map_err(|e| e.to_string())?;
            Ok(false)
        }
        _ => {
            conn.execute(
                "INSERT INTO telegram_chats (chat_id, username, first_name, requested_ts, status) \
                 VALUES (?1,?2,?3,?4,?5) \
                 ON CONFLICT(chat_id) DO UPDATE SET status = excluded.status, \
                   username = excluded.username, first_name = excluded.first_name, \
                   requested_ts = excluded.requested_ts",
                (chat_id, username, first_name, now, STATUS_PENDING),
            )
            .map_err(|e| e.to_string())?;
            // True means "this is newly pending", which is what gets the bot's reply.
            Ok(true)
        }
    }
}

/// Tick or cross a chat. Returns the message for the settings page.
pub fn decide(db_path: &Path, chat_id: &str, approve: bool) -> Result<String, String> {
    let conn = db::connect(db_path).map_err(|e| e.to_string())?;
    let status = if approve { STATUS_APPROVED } else { STATUS_REJECTED };
    let changed = conn
        .execute("UPDATE telegram_chats SET status = ?2 WHERE chat_id = ?1", (chat_id, status))
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err(format!("no chat {chat_id}"));
    }
    Ok(if approve {
        "approved: alerts to this chat will start on the next transition".into()
    } else {
        "declined: this chat will not receive alerts".into()
    })
}

/// Forget a chat entirely, so a re-request comes back as pending rather than approved.
pub fn forget(db_path: &Path, chat_id: &str) -> Result<String, String> {
    let conn = db::connect(db_path).map_err(|e| e.to_string())?;
    let changed = conn
        .execute("DELETE FROM telegram_chats WHERE chat_id = ?1", [chat_id])
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err(format!("no chat {chat_id}"));
    }
    Ok("removed".into())
}

/// What `getMe` said, kept so the page can say which bot to message.
#[derive(Debug, Clone, PartialEq)]
pub struct BotIdentity {
    pub username: String,
    pub first_name: String,
}

/// One incoming message, reduced to the parts this cares about.
#[derive(Debug, Clone, PartialEq)]
pub struct Incoming {
    pub update_id: i64,
    pub chat_id: String,
    pub username: String,
    pub first_name: String,
    pub from_bot: bool,
}

/// Parse a `getUpdates` answer into incoming messages.
///
/// Only private chats count: "chat only is fine" is a decision, and a group would deliver an alert
/// to everyone in it. Bots are skipped — a bot messaging us cannot approve itself.
pub fn parse_updates(doc: &serde_json::Value) -> Vec<Incoming> {
    let mut out = Vec::new();
    let Some(updates) = doc.get("result").and_then(|r| r.as_array()) else { return out };
    for u in updates {
        let Some(update_id) = u.get("update_id").and_then(|v| v.as_i64()) else { continue };
        let Some(msg) = u.get("message") else { continue };
        let Some(chat) = msg.get("chat") else { continue };
        // chat.type is "private" for a direct conversation; anything else is a group or channel.
        if chat.get("type").and_then(|v| v.as_str()) != Some("private") {
            continue;
        }
        let Some(chat_id) = chat.get("id").and_then(|v| v.as_i64()) else { continue };
        let username = chat.get("username").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let first_name = chat.get("first_name").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let from_bot = msg
            .get("from")
            .and_then(|f| f.get("is_bot"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        out.push(Incoming {
            update_id,
            chat_id: chat_id.to_string(),
            username,
            first_name,
            from_bot,
        });
    }
    out
}

/// The highest update id in a batch, for the next poll's offset.
pub fn next_offset(batch: &[Incoming], previous: i64) -> i64 {
    batch.iter().map(|i| i.update_id + 1).max().unwrap_or(previous)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("status.db");
        db::init(&p).unwrap();
        (dir, p)
    }

    #[test]
    fn a_chat_is_pending_until_it_is_approved() {
        let (_d, p) = setup();
        assert!(approved(&p).is_empty(), "nothing is approved before anyone asks");

        let newly = note_contact(&p, "111", "user", \"User\", 100).unwrap();
        assert!(newly, "a first contact is newly pending");
        // Pending is not approved: no alert goes anywhere yet.
        assert!(approved(&p).is_empty());
        assert_eq!(chats(&p).len(), 1);
        assert_eq!(chats(&p)[0].status, STATUS_PENDING);

        decide(&p, "111", true).unwrap();
        assert_eq!(approved(&p), vec!["111".to_string()]);
    }

    #[test]
    fn declining_keeps_it_out_of_the_delivery_list_and_off_the_page() {
        let (_d, p) = setup();
        note_contact(&p, "222", "someone", "Some One", 100).unwrap();
        decide(&p, "222", false).unwrap();
        assert!(approved(&p).is_empty());
        assert!(chats(&p).is_empty(), "a declined chat is not listed");
    }

    #[test]
    fn a_declined_chat_that_messages_again_comes_back_as_pending() {
        let (_d, p) = setup();
        note_contact(&p, "333", "x", "X", 100).unwrap();
        decide(&p, "333", false).unwrap();
        let newly = note_contact(&p, "333", "x", "X", 200).unwrap();
        assert!(newly, "they came back, so ask again");
        assert_eq!(chats(&p).len(), 1);
        assert_eq!(chats(&p)[0].status, STATUS_PENDING);
    }

    #[test]
    fn an_approved_chat_messaging_again_stays_approved() {
        // The bug this prevents: a chat that says anything after approval would be re-queued and
        // silently stop receiving alerts until someone noticed and ticked it again.
        let (_d, p) = setup();
        note_contact(&p, "444", "x", "X", 100).unwrap();
        decide(&p, "444", true).unwrap();
        let newly = note_contact(&p, "444", "renamed", "New Name", 200).unwrap();
        assert!(!newly, "an approved chat must not be re-queued");
        assert_eq!(approved(&p), vec!["444".to_string()]);
        assert_eq!(chats(&p)[0].username, "renamed", "but the name is kept current");
    }

    #[test]
    fn two_chats_can_be_approved_at_once() {
        let (_d, p) = setup();
        for id in ["555", "666"] {
            note_contact(&p, id, "u", "U", 100).unwrap();
            decide(&p, id, true).unwrap();
        }
        assert_eq!(approved(&p), vec!["555".to_string(), "666".to_string()]);
    }

    #[test]
    fn forgetting_removes_it_completely() {
        let (_d, p) = setup();
        note_contact(&p, "777", "x", "X", 100).unwrap();
        decide(&p, "777", true).unwrap();
        forget(&p, "777").unwrap();
        assert!(approved(&p).is_empty());
        assert!(chats(&p).is_empty());
    }

    #[test]
    fn the_token_is_stored_outside_the_config_file_and_can_be_cleared() {
        let (_d, p) = setup();
        assert!(token(&p).is_none());
        set_setting(&p, TOKEN_KEY, "123:abc").unwrap();
        assert_eq!(token(&p).as_deref(), Some("123:abc"));
        clear_setting(&p, TOKEN_KEY).unwrap();
        assert!(token(&p).is_none());
    }

    #[test]
    fn only_private_messages_count() {
        let doc = serde_json::json!({
            "ok": true,
            "result": [
                {"update_id": 10, "message": {"chat": {"id": 1, "type": "private", "username": "a", "first_name": "A"}, "from": {"is_bot": false}}},
                {"update_id": 11, "message": {"chat": {"id": -2, "type": "group", "title": "G"}, "from": {"is_bot": false}}},
                {"update_id": 12, "message": {"chat": {"id": 3, "type": "private"}, "from": {"is_bot": true}}}
            ]
        });
        let got = parse_updates(&doc);
        assert_eq!(got.len(), 2, "the group must be ignored");
        assert_eq!(got[0].chat_id, "1");
        assert!(!got[0].from_bot);
        assert!(got[1].from_bot, "a bot is parsed, and skipped later");
        assert_eq!(next_offset(&got, 0), 13);
    }

    #[test]
    fn an_error_answer_yields_no_updates() {
        let doc = serde_json::json!({"ok": false, "error_code": 401, "description": "Unauthorized"});
        assert!(parse_updates(&doc).is_empty());
        // and an offset is unchanged rather than reset to zero, so nothing is re-delivered
        assert_eq!(next_offset(&[], 42), 42);
    }
}
