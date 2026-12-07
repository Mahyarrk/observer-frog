//! The dashboard's view of the Drive connection.
//!
//! The consent flow blocks on a browser for up to five minutes. Running that inside a request would
//! freeze the dashboard, so it happens on its own thread and the UI polls this state instead. That is
//! also why this is a plain struct behind a mutex rather than a future: there is no executor here.

use crate::drive::DriveSettings;

/// Where the connection stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    /// No token on this machine.
    Disconnected,
    /// A browser is open somewhere, waiting for the redirect.
    Connecting,
    /// A token is stored and was accepted the last time it was used.
    Connected,
    /// A token is stored and Google refused it. Named separately because the fix differs: one is a
    /// sign-in, the other is not a thing retrying sorts out.
    NeedsReauth,
    /// The last attempt failed for a reason that is worth retrying, such as a quota.
    Failed,
}

#[derive(Debug, Clone)]
pub struct DriveState {
    pub phase: Phase,
    /// The URL to open, while `phase` is `Connecting`. Shown in the UI, because a browser that does
    /// not open (over SSH, or on a headless box) is common and the link is then the only way in.
    pub url: String,
    /// The last thing that happened, in one sentence, for the settings row.
    pub message: String,
    /// The local date of the last successful upload, `YYYY-MM-DD`. The nightly rule reads this and
    /// nothing else, so a run that failed does not advance it.
    pub last_ok: Option<String>,
}

impl Default for DriveState {
    fn default() -> Self {
        Self {
            phase: Phase::Disconnected,
            url: String::new(),
            message: String::new(),
            last_ok: None,
        }
    }
}

impl DriveState {
    /// What the settings row shows, and never a claim that is not true.
    ///
    /// A backup that failed quietly is worse than no backup, so every state has a sentence and none
    /// of them imply success.
    pub fn summary(&self, settings: &DriveSettings) -> String {
        if !settings.enabled {
            return "Off. Tick the box to back up nightly.".to_string();
        }
        match self.phase {
            Phase::Disconnected => "Not connected to Google Drive.".to_string(),
            Phase::Connecting => "Waiting for you to approve access in the browser.".to_string(),
            Phase::Connected => match &self.last_ok {
                Some(d) => format!(
                    "Connected. Folder {}, keeping the newest {}. Last backup {}.",
                    settings.folder, settings.keep, d
                ),
                None => format!(
                    "Connected. Folder {}, keeping the newest {}. No backup has run yet.",
                    settings.folder, settings.keep
                ),
            },
            Phase::NeedsReauth => {
                "Google refused the stored token. Press Connect to sign in again.".to_string()
            }
            Phase::Failed => {
                if self.message.is_empty() {
                    "The last backup failed and will be retried.".to_string()
                } else {
                    format!("The last backup failed: {}. It will be retried.", self.message)
                }
            }
        }
    }

    /// Whether a nightly run may be attempted at all.
    ///
    /// `NeedsReauth` stops attempting, because a dead credential is not something the next wave
    /// fixes and hammering it every minute is how an account gets flagged.
    pub fn may_attempt(&self) -> bool {
        matches!(self.phase, Phase::Connected | Phase::Failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on() -> DriveSettings {
        DriveSettings { enabled: true, folder: "ObserverFrog".into(), keep: 7, hour: 3 }
    }

    #[test]
    fn every_state_says_something_and_none_of_them_claim_a_backup() {
        for phase in [
            Phase::Disconnected,
            Phase::Connecting,
            Phase::Connected,
            Phase::NeedsReauth,
            Phase::Failed,
        ] {
            let s = DriveState { phase: phase.clone(), url: String::new(), message: String::new(), last_ok: None };
            let text = s.summary(&on());
            assert!(!text.is_empty(), "{phase:?} has no summary");
            // The claim that must never appear without a date behind it.
            assert!(!text.contains("Last backup  "), "{phase:?}: {text}");
        }
    }

    #[test]
    fn a_connected_row_that_never_ran_says_so_instead_of_implying_success() {
        let s = DriveState { phase: Phase::Connected, url: String::new(), message: String::new(), last_ok: None };
        let text = s.summary(&on());
        assert!(text.contains("No backup has run yet"), "{text}");
    }

    #[test]
    fn a_connected_row_with_a_date_names_it() {
        let s = DriveState {
            phase: Phase::Connected,
            url: String::new(),
            message: String::new(),
            last_ok: Some("2026-12-06".into()),
        };
        let text = s.summary(&on());
        assert!(text.contains("2026-12-06"), "{text}");
        assert!(text.contains("ObserverFrog"), "{text}");
    }

    #[test]
    fn off_says_off_even_when_a_token_is_stored() {
        // Unticking the box must not leave a row implying nightly backups are happening.
        let s = DriveState { phase: Phase::Connected, url: String::new(), message: String::new(), last_ok: Some("2026-12-06".into()) };
        let text = s.summary(&DriveSettings::default());
        assert!(text.starts_with("Off"), "{text}");
    }

    #[test]
    fn a_dead_credential_stops_attempts_and_a_quota_does_not() {
        let needs = DriveState { phase: Phase::NeedsReauth, url: String::new(), message: String::new(), last_ok: None };
        assert!(!needs.may_attempt(), "a dead token must not be retried every wave");

        let failed = DriveState { phase: Phase::Failed, url: String::new(), message: "quota".into(), last_ok: None };
        assert!(failed.may_attempt(), "a transient failure should be retried");

        let ready = DriveState { phase: Phase::Connected, url: String::new(), message: String::new(), last_ok: None };
        assert!(ready.may_attempt());
    }

    #[test]
    fn a_failure_reason_is_carried_into_the_row_rather_than_swallowed() {
        let s = DriveState { phase: Phase::Failed, url: String::new(), message: "quota exceeded".into(), last_ok: None };
        assert!(s.summary(&on()).contains("quota exceeded"));
    }
}
