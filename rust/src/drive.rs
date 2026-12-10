//! Nightly backup to Google Drive, through `rclone-gdrive-rust`.
//!
//! The archive is the same one `GET /api/backup/export` produces, so a restore from Drive is the
//! existing restore path and `verify` can check what was uploaded.
//!
//! Three decisions are in here rather than in the UI:
//!
//! * **The token lives beside the database**, in this install's own state directory, mode 0600. Not in
//!   the config, for the same reason the node token is not: a file with a secret gets committed.
//! * **The nightly run is a date comparison, not a timer.** The wave already ticks every 15 to 60
//!   seconds, so "should it run?" is `last_backup_date < today`. A machine asleep at 03:00 therefore
//!   catches up when it wakes instead of skipping the night. A timer inside the poll thread is how a
//!   monitor starts missing waves.
//! * **A failure records nothing**, so the next wave retries. Only a success advances the date.

use std::path::{Path, PathBuf};

/// Everything the Drive integration needs to know, read from the config file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveSettings {
    pub enabled: bool,
    /// Created under My Drive on first use if it is absent.
    pub folder: String,
    /// How many archives to leave. Older ones are deleted by this crate's own retention, not Drive's.
    pub keep: usize,
    /// The hour after which a nightly run may start, local time.
    pub hour: u32,
    /// The operator's own OAuth client, when they supply one.
    ///
    /// Empty means "use the shared client this crate ships", which is what a token already minted
    /// against it needs in order to refresh. Supplying these switches both the consent screen and the
    /// refresh to the operator's own project — and an existing token must then be re-minted, because a
    /// refresh token only works with the client that issued it.
    pub client_id: String,
    pub client_secret: String,
}

impl Default for DriveSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            folder: "ObserverFrog".into(),
            keep: 7,
            hour: 3,
            client_id: String::new(),
            client_secret: String::new(),
        }
    }
}

impl DriveSettings {
    /// The operator's own OAuth client, or nothing.
    ///
    /// There is no fallback any more. This program used to borrow rclone's published client, which
    /// made the consent screen say rclone and left the whole feature at the mercy of someone else's
    /// rate limits — and then their retirement of it. A Drive connection now requires a client the
    /// operator owns, and until they supply one the button does not pretend to work.
    pub fn credentials(&self) -> Option<(String, String)> {
        let id = self.client_id.trim();
        let secret = self.client_secret.trim();
        if id.is_empty() || secret.is_empty() {
            None
        } else {
            Some((id.to_string(), secret.to_string()))
        }
    }

    /// Whether the operator supplied their own client, for the UI to say which one is in use.
    pub fn uses_own_client(&self) -> bool {
        !self.client_id.trim().is_empty() && !self.client_secret.trim().is_empty()
    }

    /// Read `[backup.drive]`. Absent means off, which is what every existing install gets.
    pub fn from_table(t: Option<&toml::Table>) -> Result<Self, crate::config::ConfigError> {
        let Some(t) = t else { return Ok(Self::default()) };
        let enabled = t.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
        let folder = t
            .get("folder")
            .and_then(|v| v.as_str())
            .unwrap_or("ObserverFrog")
            .trim()
            .to_string();
        if folder.is_empty() {
            return Err(crate::config::ConfigError(
                "[backup.drive] folder cannot be empty".into(),
            ));
        }
        if folder.contains('/') || folder.contains('\\') {
            return Err(crate::config::ConfigError(format!(
                "[backup.drive] folder {folder:?} is a name, not a path"
            )));
        }
        let keep = t.get("keep").and_then(|v| v.as_integer()).unwrap_or(7).max(1) as usize;
        let hour = t.get("hour").and_then(|v| v.as_integer()).unwrap_or(3);
        if !(0..24).contains(&hour) {
            return Err(crate::config::ConfigError(format!(
                "[backup.drive] hour must be 0 to 23, got {hour}"
            )));
        }
        let cred = |k: &str| t.get(k).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        Ok(Self {
            enabled,
            folder,
            keep,
            hour: hour as u32,
            client_id: cred("client_id"),
            client_secret: cred("client_secret"),
        })
    }
}

/// Where this install keeps its Drive token.
///
/// Beside `status.db` rather than in a dotfile of its own, because a backup of this install and the
/// credential to upload it belong together: restoring the state directory restores both.
pub fn token_path(state_dir: &Path) -> PathBuf {
    state_dir.join("drive-token.json")
}

/// Whether a nightly run is due, given the date of the last success.
///
/// Dates are `YYYY-MM-DD` strings from the local clock, so the comparison is a plain string compare
/// and cannot be confused by a timezone change mid-run.
///
/// The rule: run once per calendar day, and only after `hour`. Keying on the date rather than on
/// "it is exactly 03:00" is what makes a sleeping machine catch up instead of skipping the night.
pub fn is_due(last_ok: Option<&str>, today: &str, hour_now: u32, settings: &DriveSettings) -> bool {
    if !settings.enabled {
        return false;
    }
    if hour_now < settings.hour {
        return false;
    }
    match last_ok {
        None => true,
        Some(d) => d.trim() < today.trim(),
    }
}

/// The archive name, including the machine, so one Drive can hold several machines' backups.
///
/// `observer-frog-<node>-20261206-1922.tar`
///
/// The node belongs in the name for two reasons, and both are about more than tidiness:
///
/// * **Two machines must not fight over one name.** Without it the second machine's upload would
///   overwrite or duplicate the first's, and a folder would accumulate `(1)` copies.
/// * **Retention must be per machine.** Deleting by age across a shared folder would have one
///   machine pruning another's backups, which is the quiet way to lose the thing you were keeping.
///
/// The timestamp keeps the text sort chronological, so a folder listing reads as a timeline.
pub fn archive_name(node: &str, stamp: &str) -> String {
    let digits: String = stamp.chars().filter(|c| c.is_ascii_digit()).collect();
    // Seconds are kept when the stamp has them. Without them two runs inside one minute produce the
    // same name, which is how a folder got two identical archives — one from the wave and one from the
    // button. Single-flight stops the common case; the second is what stops the rest.
    let (day, clock) = if digits.len() >= 14 {
        (digits[0..8].to_string(), digits[8..14].to_string())
    } else if digits.len() >= 12 {
        (digits[0..8].to_string(), digits[8..12].to_string())
    } else {
        (digits.clone(), String::new())
    };
    let who = node_slug(node);
    if clock.is_empty() {
        format!("observer-frog-{who}-{day}.tar")
    } else {
        format!("observer-frog-{who}-{day}-{clock}.tar")
    }
}

/// The name a machine appears under in a filename.
///
/// Lowercase, alphanumerics and single dashes. A display name is free text ("Mahyar's Mac mini"), and
/// a quote or a slash in a filename is at best ugly and at worst a second bug. Anything that slugifies
/// to nothing falls back to `node`, which still keeps archives apart by timestamp.
pub fn node_slug(node: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in node.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            dash = false;
        } else if !out.is_empty() && !dash {
            out.push('-');
            dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "node".to_string()
    } else {
        // A very long hostname would make an awkward filename; 32 characters is plenty to tell
        // machines apart and keeps the timestamp visible in a listing.
        trimmed.chars().take(32).collect()
    }
}

/// The prefix every archive from this machine shares, for retention.
///
/// `observer-frog-<slug>-`. Pruning filters on this, so one machine never deletes another's backups.
pub fn archive_prefix(node: &str) -> String {
    format!("observer-frog-{}-", node_slug(node))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on() -> DriveSettings {
        DriveSettings { enabled: true, ..Default::default() }
    }

    #[test]
    fn nothing_runs_unless_it_is_switched_on() {
        // The default, and the reason an upgrade never starts uploading someone's archive.
        assert!(!is_due(None, "2026-12-06", 23, &DriveSettings::default()));
        assert!(is_due(None, "2026-12-06", 3, &on()));
    }

    #[test]
    fn the_hour_is_respected_so_it_is_a_nightly_backup_not_an_hourly_one() {
        let s = on();
        assert!(!is_due(None, "2026-12-06", 2, &s), "before the hour");
        assert!(is_due(None, "2026-12-06", 3, &s), "the hour itself");
        assert!(is_due(None, "2026-12-06", 23, &s), "later the same day");
    }

    #[test]
    fn one_run_per_day_and_a_missed_night_catches_up() {
        let s = on();
        assert!(!is_due(Some("2026-12-06"), "2026-12-06", 12, &s), "already ran today");
        // The machine was asleep at 03:00 and woke at noon: the date moved, so it runs now.
        assert!(is_due(Some("2026-12-05"), "2026-12-06", 12, &s), "a missed night must catch up");
        assert!(is_due(Some("2026-11-30"), "2026-12-06", 12, &s), "several days behind");
    }

    #[test]
    fn a_future_date_from_a_bad_clock_does_not_loop_forever() {
        // If the clock is wrong the stored date can be ahead; treating that as "already ran" is the
        // safe direction, because it stops a run every wave.
        let s = on();
        assert!(!is_due(Some("2027-01-01"), "2026-12-06", 12, &s));
    }

    #[test]
    fn the_folder_is_a_name_and_a_path_is_refused() {
        let t: toml::Table = r#"enabled = true
folder = "Backups/ObserverFrog""#
            .parse()
            .unwrap();
        assert!(DriveSettings::from_table(Some(&t)).is_err());

        let t: toml::Table = r#"enabled = true
folder = """#
            .parse()
            .unwrap();
        assert!(DriveSettings::from_table(Some(&t)).is_err());

        let t: toml::Table = r#"enabled = true
folder = "ObserverFrog"
keep = 7
hour = 3"#
            .parse()
            .unwrap();
        let s = DriveSettings::from_table(Some(&t)).unwrap();
        assert!(s.enabled);
        assert_eq!(s.keep, 7);
        assert_eq!(s.folder, "ObserverFrog");
    }

    #[test]
    fn an_hour_outside_the_day_is_refused() {
        let t: toml::Table = "enabled = true\nhour = 24".parse().unwrap();
        assert!(DriveSettings::from_table(Some(&t)).is_err());
        let t: toml::Table = "enabled = true\nhour = -1".parse().unwrap();
        assert!(DriveSettings::from_table(Some(&t)).is_err());
    }

    #[test]
    fn an_absent_table_is_off_rather_than_an_error() {
        let s = DriveSettings::from_table(None).unwrap();
        assert!(!s.enabled);
        assert_eq!(s.folder, "ObserverFrog");
        assert_eq!(s.keep, 7);
    }

    #[test]
    fn an_archive_name_sorts_chronologically_as_text() {
        // Retention sorts by creation time from Drive, but a name that also sorts makes a folder
        // readable and makes a wrong ordering obvious at a glance.
        let a = archive_name("mac-mini", "2026-12-06T19:22:25");
        let b = archive_name("mac-mini", "2026-12-07T03:00:00");
        assert_eq!(a, "observer-frog-mac-mini-20261206-192225.tar");
        assert!(a < b, "{a} should sort before {b}");
    }

    #[test]
    fn two_machines_never_produce_the_same_file_name() {
        // The reason the node is in the name: one Drive, several machines.
        let a = archive_name("mac-mini", "2026-12-07T03:00:00");
        let b = archive_name("miix320", "2026-12-07T03:00:00");
        assert_ne!(a, b, "two machines collided on one name");
        assert_eq!(a, "observer-frog-mac-mini-20261207-030000.tar");
        assert_eq!(b, "observer-frog-miix320-20261207-030000.tar");
    }

    #[test]
    fn retention_for_one_machine_cannot_see_anothers_files() {
        // The prefix is what keeps one machine's prune from deleting another's history.
        let ours = archive_prefix("Mac mini");
        assert_eq!(ours, "observer-frog-mac-mini-");
        let names = [
            "observer-frog-mac-mini-20261207-0300.tar",
            "observer-frog-miix320-20261207-0300.tar",
            "observer-frog-mac-mini-20261206-0300.tar",
        ];
        let mine: Vec<&&str> = names.iter().filter(|n| n.starts_with(&ours)).collect();
        assert_eq!(mine.len(), 2, "the prefix caught the wrong set: {mine:?}");
        assert!(!mine.iter().any(|n| n.contains("miix")), "{mine:?}");
    }

    #[test]
    fn a_free_text_display_name_becomes_a_usable_filename() {
        // "Mahyar's Mac mini" must not put an apostrophe or a space into a filename.
        assert_eq!(node_slug("Mahyar's Mac mini"), "mahyar-s-mac-mini");
        assert_eq!(node_slug("  spaced  out  "), "spaced-out");
        assert_eq!(node_slug("UPPER"), "upper");
        // Nothing usable at all still has to be distinguishable, so it falls back to a word rather
        // than an empty string that would collapse the prefix to `observer-frog--`.
        assert_eq!(node_slug("***"), "node");
        assert_eq!(node_slug(""), "node");
        // A path separator never reaches a filename.
        assert!(!node_slug("a/b").contains('/'));
    }

    #[test]
    fn a_very_long_hostname_is_shortened_so_the_timestamp_stays_visible() {
        let long = "a".repeat(60);
        let slug = node_slug(&long);
        assert_eq!(slug.len(), 32, "{slug}");
    }
}
