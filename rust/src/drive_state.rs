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
    /// No OAuth client configured, so no sign-in and no refresh is possible.
    NeedsClient,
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
    /// Whether a backup is running right now.
    ///
    /// Without this, two callers both start one: enabling the checkbox makes the wave consider the
    /// night due, and pressing "Back up now" at the same moment starts a second. Two uploads of the
    /// same archive landed in the folder with the same name, which is exactly what happened the first
    /// time this was switched on.
    pub running: bool,
    /// The pending consent request, kept so a code approved on another device can be exchanged.
    ///
    /// Google redirects to `127.0.0.1:<port>` on whatever machine holds the browser, and it rejects a
    /// LAN redirect outright, so a phone can never complete this automatically. It gets a "cannot
    /// connect" page with the code in its address bar; keeping the request here is what lets that code
    /// be pasted back and exchanged. Holds a PKCE verifier, so it lives in memory only and is cleared
    /// the moment the flow ends.
    pub pending: Option<rclone_gdrive_rust::ConsentRequest>,
}

impl Default for DriveState {
    fn default() -> Self {
        Self {
            phase: Phase::Disconnected,
            url: String::new(),
            message: String::new(),
            last_ok: None,
            running: false,
            pending: None,
        }
    }
}

impl DriveState {
    /// What the settings row shows, and never a claim that is not true.
    ///
    /// A backup that failed quietly is worse than no backup, so every state has a sentence and none
    /// of them imply success.
    pub fn summary(&self, settings: &DriveSettings) -> String {
        // A sign-in in progress outranks "off": the operator pressed a button and is waiting, and the
        // row answering with a configuration note reads as the button having done nothing.
        if self.phase == Phase::Connecting {
            return "Approve the sign-in, then paste the address it sends you back to.".to_string();
        }
        if self.phase == Phase::NeedsClient {
            return "Add your own Google OAuth client above to connect Drive.".to_string();
        }
        if !settings.enabled {
            return "Off. Tick the box to back up nightly.".to_string();
        }
        match self.phase {
            Phase::Disconnected => "Not connected to Google Drive.".to_string(),
            Phase::Connecting => "Approve the sign-in, then paste the address it sends you back to."
                .to_string(),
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
            Phase::NeedsClient => "Add your own Google OAuth client above to connect Drive.".to_string(),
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
        // Only these may attempt a run. A missing client is not something a retry fixes.
        matches!(self.phase, Phase::Connected | Phase::Failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on() -> DriveSettings {
        DriveSettings { enabled: true, ..Default::default() }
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
            let s = DriveState { phase: phase.clone(), ..Default::default() };
            let text = s.summary(&on());
            assert!(!text.is_empty(), "{phase:?} has no summary");
            // The claim that must never appear without a date behind it.
            assert!(!text.contains("Last backup  "), "{phase:?}: {text}");
        }
    }

    #[test]
    fn a_connected_row_that_never_ran_says_so_instead_of_implying_success() {
        let s = DriveState { phase: Phase::Connected, ..Default::default() };
        let text = s.summary(&on());
        assert!(text.contains("No backup has run yet"), "{text}");
    }

    #[test]
    fn a_connected_row_with_a_date_names_it() {
        let s = DriveState {
            phase: Phase::Connected,
            last_ok: Some("2026-12-06".into()),
            ..Default::default()
        };
        let text = s.summary(&on());
        assert!(text.contains("2026-12-06"), "{text}");
        assert!(text.contains("ObserverFrog"), "{text}");
    }

    #[test]
    fn off_says_off_even_when_a_token_is_stored() {
        // Unticking the box must not leave a row implying nightly backups are happening.
        let s = DriveState { phase: Phase::Connected, last_ok: Some("2026-12-06".into()), ..Default::default() };
        let text = s.summary(&DriveSettings::default());
        assert!(text.starts_with("Off"), "{text}");
    }

    #[test]
    fn a_dead_credential_stops_attempts_and_a_quota_does_not() {
        let needs = DriveState { phase: Phase::NeedsReauth, ..Default::default() };
        assert!(!needs.may_attempt(), "a dead token must not be retried every wave");

        let failed = DriveState { phase: Phase::Failed, message: "quota".into(), ..Default::default() };
        assert!(failed.may_attempt(), "a transient failure should be retried");

        let ready = DriveState { phase: Phase::Connected, ..Default::default() };
        assert!(ready.may_attempt());
    }

    #[test]
    fn a_failure_reason_is_carried_into_the_row_rather_than_swallowed() {
        let s = DriveState { phase: Phase::Failed, message: "quota exceeded".into(), ..Default::default() };
        assert!(s.summary(&on()).contains("quota exceeded"));
    }
}
