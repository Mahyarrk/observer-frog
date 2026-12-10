//! The Drive upload itself: build the archive, put it in a folder, keep the newest N.
//!
//! Everything here blocks on the network, so it runs on its own thread. A wave that waited for an
//! upload would miss its own interval, and a monitor that skips waves is worse than one that backs up
//! late.

use crate::drive::{self, DriveSettings};
use rclone_gdrive_rust::{Client, Error as DriveError, TokenStore};
use std::path::{Path, PathBuf};

/// What one attempt achieved, so the caller records the date only when something actually uploaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriveOutcome {
    /// The archive is in Drive. `removed` lists what retention deleted.
    Uploaded { name: String, bytes: usize, removed: Vec<String> },
    /// No token on this machine, or the token is unusable. A person has to press Connect.
    NotConnected,
    /// The token exists and Google refused it. Distinct from `NotConnected` because the fix differs:
    /// one needs a sign-in, the other says the credential is dead and must be replaced.
    NeedsReauth,
    /// A token may be stored, but no OAuth client is configured, so it cannot be refreshed.
    NeedsClient,
}

/// Build the archive the export route also serves, so a restore from Drive is the same path.
///
/// `extra` carries the config file, which this module does not know the location of.
fn build_archive(db_path: &Path, config_path: Option<&Path>) -> Result<Vec<u8>, String> {
    let mut extra: Vec<(String, PathBuf)> = Vec::new();
    if let Some(p) = config_path {
        if p.is_file() {
            extra.push(("config.toml".to_string(), p.to_path_buf()));
        }
    }
    crate::backup::build(db_path, &extra)
}

/// Run one backup: connect, ensure the folder, upload, prune.
///
/// The `Result` is the honest verdict, because the caller records the date only on success. A failure
/// that recorded a date would make the next night skip.
pub fn run_once(
    state_dir: &Path,
    db_path: &Path,
    config_path: Option<&Path>,
    settings: &DriveSettings,
    node: &str,
) -> Result<DriveOutcome, String> {
    let store = TokenStore::new(drive::token_path(state_dir));
    if !store.exists() {
        return Ok(DriveOutcome::NotConnected);
    }
    let token = match store.load() {
        Ok(t) => t,
        // A missing or unreadable token means a person has to reconnect, and retrying will not help.
        Err(_) => return Ok(DriveOutcome::NeedsReauth),
    };

    // A token can only be refreshed by the client that issued it, so without a client there is
    // nothing to do with a stored token except say so.
    let Some((cid, secret)) = settings.credentials() else {
        return Ok(DriveOutcome::NeedsClient);
    };
    let mut client = Client::new(token, cid, secret);

    // Any step may refresh the access token, and the refreshed value is worth keeping even if the
    // step after it fails. Discarding it made the next run refresh again from the same stale token,
    // which is how `expires_at` stayed at its sentinel after a run that had in fact authenticated.
    let result = (|| -> Result<DriveOutcome, String> {
        let folder_id = client
            .ensure_folder(&settings.folder)
            .map_err(classify)?;
        let archive = build_archive(db_path, config_path)?;
        let name = drive::archive_name(&node, &now_stamp());
        client.upload(&folder_id, &name, &archive).map_err(classify)?;

        // Retention is ours and **scoped to this machine**. The library's `prune` deletes by age
        // across the whole folder, which would have one machine delete another's backups when several
        // share a Drive. Filtering on this machine's prefix is the whole fix.
        let removed = prune_own(&mut client, &folder_id, &node, settings.keep)?;
        Ok(DriveOutcome::Uploaded { name, bytes: archive.len(), removed })
    })();

    // Whatever happened, keep a refreshed token: it is a credential this run earned.
    let _ = store.save(client.token());
    result
}

/// Delete this machine's oldest archives beyond `keep`, and nothing else.
///
/// Deliberately not the library's folder-wide prune: with two machines in one folder that would
/// delete the other machine's history, which is the failure this whole naming scheme exists to
/// prevent.
fn prune_own(
    client: &mut Client,
    folder_id: &str,
    node: &str,
    keep: usize,
) -> Result<Vec<String>, String> {
    let prefix = drive::archive_prefix(node);
    let mut mine: Vec<_> = client
        .list_all(folder_id)
        .map_err(classify)?
        .into_iter()
        .filter(|f| f.name.starts_with(&prefix))
        .collect();
    // Newest first, by Drive's creation time rather than by name, so the rule does not depend on the
    // naming convention holding.
    mine.sort_by(|a, b| b.created_time.cmp(&a.created_time));
    let mut removed = Vec::new();
    for f in mine.into_iter().skip(keep) {
        client.delete(&f.id).map_err(classify)?;
        removed.push(f.name);
    }
    Ok(removed)
}

/// Turn a Drive error into the one sentence the settings row shows.
///
/// The distinction the caller acts on: `NeedsReauth` stops attempting, everything else retries on the
/// next wave.
fn classify(e: DriveError) -> String {
    // Google's quota body is a page of JSON with a help link. The settings row has room for one
    // sentence, and what the operator needs from it is "wait" versus "do something".
    let text = e.to_string();
    if text.contains("rateLimitExceeded") || text.contains("RATE_LIMIT_EXCEEDED") {
        return "Google Drive is rate-limiting requests right now; it will retry".to_string();
    }
    if text.contains("SERVICE_DISABLED") || text.contains("has not been used") {
        return "the Drive API is not enabled for this client".to_string();
    }
    // Anything else, clipped so a wall of JSON cannot escape into the UI.
    let one_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    one_line.chars().take(180).collect()
}

/// A local timestamp for the archive name, `YYYY-MM-DDTHH:MM:SS`.
fn now_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // Reuse the local clock the quiet-hours rule already reads, so the two cannot disagree about
    // what day it is.
    let (weekday, minute) = crate::quiet::local_now();
    let _ = weekday;
    let day = local_date();
    let hh = minute / 60;
    let mm = minute % 60;
    format!("{day}T{hh:02}:{mm:02}:{:02}", (secs % 60).abs())
}

/// The local date as `YYYY-MM-DD`, for both the archive name and the once-a-day rule.
pub fn local_date() -> String {
    // `libc::localtime_r` is the only portable way to ask for this without a timezone crate, and it
    // is the same call `quiet::local_now` makes.
    #[cfg(unix)]
    {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let t = secs as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let ok = unsafe { libc::localtime_r(&t, &mut tm) };
        if !ok.is_null() {
            return format!(
                "{:04}-{:02}-{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday
            );
        }
    }
    // Fallback: UTC, which is right except across a midnight that a timezone would have moved.
    let days = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0) as i64;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Days since the epoch to a civil date. Howard Hinnant's algorithm, which is the standard way to do
/// this without a dependency.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// The hour of the local clock, for the `>= hour` half of the nightly rule.
pub fn local_hour() -> u32 {
    crate::quiet::local_now().1 / 60
}

/// Run one attempt and record the outcome, for both the nightly check and the manual button.
///
/// The date advances only on `Uploaded`. Everything else leaves it alone, so the next wave tries
/// again instead of the night being marked as done.
pub fn run_and_record(
    state: &std::sync::Arc<std::sync::Mutex<crate::drive_state::DriveState>>,
    cfg: &crate::config::Config,
) {
    // Single flight. Enabling the checkbox makes the wave due, and pressing "Back up now" at the same
    // moment used to start a second run — two identical archives in the folder.
    {
        let mut s = state.lock().unwrap();
        if s.running {
            return;
        }
        s.running = true;
    }
    run_and_record_inner(state, cfg);
    state.lock().unwrap().running = false;
}

fn run_and_record_inner(
    state: &std::sync::Arc<std::sync::Mutex<crate::drive_state::DriveState>>,
    cfg: &crate::config::Config,
) {
    let state_dir = cfg
        .db_path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));

    let outcome = match run_once(
        &state_dir,
        &cfg.db_path,
        cfg.path.as_deref(),
        &cfg.drive,
        &cfg.node_name,
    ) {
        Ok(o) => o,
        // A string here means the local step failed: reading the database, or the archive build.
        Err(why) => {
            let mut s = state.lock().unwrap();
            s.phase = crate::drive_state::Phase::Failed;
            s.message = why;
            return;
        }
    };

    let mut s = state.lock().unwrap();
    match outcome {
        DriveOutcome::Uploaded { name, bytes, removed } => {
            s.phase = crate::drive_state::Phase::Connected;
            s.message = format!(
                "Uploaded {name} ({bytes} bytes), removed {} old archive(s)",
                removed.len()
            );
            s.last_ok = Some(local_date());
        }
        DriveOutcome::NotConnected => {
            s.phase = crate::drive_state::Phase::Disconnected;
            s.message.clear();
        }
        DriveOutcome::NeedsClient => {
            s.phase = crate::drive_state::Phase::NeedsClient;
            s.message.clear();
        }
        DriveOutcome::NeedsReauth => {
            // Stops attempting: the next wave reads `may_attempt` and leaves a dead credential alone.
            s.phase = crate::drive_state::Phase::NeedsReauth;
            s.message.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_local_date_is_a_real_date() {
        let d = local_date();
        assert_eq!(d.len(), 10, "{d}");
        let parts: Vec<&str> = d.split('-').collect();
        assert_eq!(parts.len(), 3, "{d}");
        let year: i64 = parts[0].parse().unwrap();
        assert!(year >= 2024 && year < 2100, "{d}");
        let month: u32 = parts[1].parse().unwrap();
        assert!((1..=12).contains(&month), "{d}");
        let day: u32 = parts[2].parse().unwrap();
        assert!((1..=31).contains(&day), "{d}");
    }

    #[test]
    fn the_civil_calendar_matches_known_dates() {
        // Pinned against dates anyone can check, because an off-by-one epoch here silently dates
        // every archive wrong.
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_000), (2022, 1, 8));
        assert_eq!(civil_from_days(20_000), (2024, 10, 4));
    }

    #[test]
    fn the_hour_is_a_clock_hour() {
        assert!(local_hour() < 24);
    }
}
