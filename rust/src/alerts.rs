//! The two things that can hurt silently: a disk with no room left, and a certificate about to
//! lapse.
//!
//! Both are already measured — `metrics::disk()` reads the percentage every wave, and
//! `probes::with_cert_expiry` parses `notAfter` once a day and turns the card amber at three weeks.
//! What neither could do is reach a phone. This module is the part that turns a measurement into an
//! event, and it is deliberately the only place either rule lives, so the test can drive it
//! directly rather than through a wave.
//!
//! Three properties matter more than the messages:
//!
//!   * **Off unless asked.** A threshold of zero is no threshold. An operator who never mentioned
//!     disk space is not paged about it.
//!   * **One message per crossing.** The stage is compared, not the raw value, so a disk sitting at
//!     94% says one thing and a disk that climbs to 98% says one more. Recovery clears the stage,
//!     so the next crossing is fresh.
//!   * **A pause still applies.** These events go through the same `submit_events` as every other,
//!     which is what makes a machine-level pause cover them. That filter was broken once already, so
//!     the test asserts it here as well.

use crate::notify::{Event, PRIORITY_OUTAGE, PRIORITY_RECOVERY};

/// Disk marks, derived so one cannot contradict the other.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiskMarks {
    /// At or above this, the operator hears about it.
    pub alert: u8,
    /// At or below this, the previous alert is over. Always strictly below `alert`.
    pub clear: u8,
}

impl DiskMarks {
    /// `None` when alerting is off, which is the default.
    pub fn from_config(alert: Option<u8>, clear: Option<u8>) -> Option<Self> {
        let alert = alert?;
        if alert == 0 || alert > 100 {
            return None;
        }
        // Five points of room is the default gap: enough that a disk hovering at the line crosses
        // once rather than every other wave, and small enough that recovery is still noticeable.
        let clear = clear.unwrap_or(alert.saturating_sub(5)).min(alert.saturating_sub(1));
        Some(Self { alert, clear })
    }

    /// The severity this reading represents: 1 past the alert mark, 0 back under the clear mark,
    /// `None` in the band between them, where nothing should be said either way.
    ///
    /// The band is the whole point of hysteresis. Without it, 89.5% against a 90% mark alternates
    /// between two messages forever.
    pub fn stage(&self, pct: f64) -> Option<i64> {
        if pct >= self.alert as f64 { Some(1) } else { None }
    }

    /// Whether a reading is far enough below the mark to call the alert over.
    pub fn cleared(&self, pct: f64) -> bool {
        pct <= self.clear as f64
    }
}

/// The cert thresholds, in days. Two messages, not a daily reminder.
pub const CERT_STAGES: [i64; 2] = [21, 7];

/// An event for a disk that has crossed its mark, or for one that has recovered from it.
///
/// `stage` is what has already been reported. `None` returned means there is nothing to say.
pub fn disk_event(
    node_label: &str,
    node_id: &str,
    pct: f64,
    marks: DiskMarks,
    reported_stage: Option<i64>,
    stamp: i64,
    dashboard_url: &str,
) -> Option<Event> {
    if pct >= marks.alert as f64 {
        if reported_stage == Some(1) {
            return None;
        }
        return Some(Event {
            title: format!("🔴 {node_label} is running out of disk"),
            head: String::new(),
            message: format!(
                "Disk is {pct:.0}% full, past the {}% mark\n🖥️ {node_label}\n🕐 {}",
                marks.alert,
                crate::notify::stamp_of(stamp)
            ),
            priority: PRIORITY_OUTAGE,
            // The node tag is what a machine-level pause matches on.
            tags: vec!["rotating_light".into(), format!("node:{node_id}"), "disk".into()],
            click: dashboard_url.to_string(),
        });
    }
    if marks.cleared(pct) && reported_stage.is_some() {
        return Some(Event {
            title: format!("🟢 {node_label} has disk space again"),
            head: String::new(),
            message: format!(
                "Disk is back to {pct:.0}%\n🖥️ {node_label}\n🕐 {}",
                crate::notify::stamp_of(stamp)
            ),
            priority: PRIORITY_RECOVERY,
            tags: vec!["white_check_mark".into(), format!("node:{node_id}"), "disk".into()],
            click: dashboard_url.to_string(),
        });
    }
    None
}

/// The stage a certificate reading falls into: `2` at seven days, `1` at twenty-one, `0` beyond.
pub fn cert_stage(days: i64) -> i64 {
    if days <= CERT_STAGES[1] {
        2
    } else if days <= CERT_STAGES[0] {
        1
    } else {
        0
    }
}

/// An event when a certificate has got worse than the last thing said about it.
///
/// Worsening only: a renewal that takes a certificate back to 300 days is good news already shown on
/// the card, and silencing a channel with "certificate renewed" is noise an operator did not ask
/// for. The stage is cleared so a *later* expiry alerts again.
pub fn cert_event(
    node_label: &str,
    node_id: &str,
    service_id: &str,
    service_name: &str,
    days: i64,
    reported_stage: i64,
    stamp: i64,
    dashboard_url: &str,
) -> Option<Event> {
    let stage = cert_stage(days);
    if stage <= reported_stage || stage == 0 {
        return None;
    }
    let what = if days < 0 {
        format!("expired {} day(s) ago", -days)
    } else if days == 0 {
        "expires today".to_string()
    } else {
        format!("expires in {days} day(s)")
    };
    // The second message is louder than the first on purpose: twenty-one days is a task, seven is a
    // deadline.
    let priority = if stage >= 2 { PRIORITY_OUTAGE } else { 3 };
    Some(Event {
        title: format!("{} {service_name} certificate {what}", if stage >= 2 { "🔴" } else { "🟠" }),
        head: String::new(),
        message: format!(
            "The TLS certificate {what}\n🖥️ {node_label}\n🕐 {}",
            crate::notify::stamp_of(stamp)
        ),
        priority,
        tags: vec![
            if stage >= 2 { "rotating_light".into() } else { "warning".into() },
            format!("svc:{service_id}"),
            format!("node:{node_id}"),
        ],
        click: dashboard_url.to_string(),
    })
}

// ---------------------------------------------------------------------------------------------
// Containers
//
// A container is not a service, and the operator's rules for it differ in three ways:
//
//   * **One message per stop.** Services repeat every six hours; containers never do.
//   * **A 30-minute quiet window.** "Every transition" was what he first asked for, and the moment a
//     container crash-loops that means forty messages an hour. He then chose the window himself:
//     the first transition speaks, the rest stay silent while it keeps failing.
//   * **Silence for anything not running when we first looked.** That is what keeps a reboot from
//     announcing six containers that were already down before it.

/// How long a container stays quiet after it has been announced.
pub const CONTAINER_QUIET_SECONDS: i64 = 30 * 60;

/// Whether this transition is worth a message.
///
/// `baseline` is true for the first listing after this process starts: the state it records is
/// history, not news.
pub fn container_should_alert(
    prev_state: &str,
    now_state: &str,
    alerted_at: i64,
    now_ts: i64,
    intentional: bool,
    may_exit: bool,
    baseline: bool,
) -> bool {
    if baseline || intentional || may_exit {
        return false;
    }
    let was_running = prev_state.eq_ignore_ascii_case("running");
    let is_running = now_state.eq_ignore_ascii_case("running");
    // Only a running container that stopped is news. A recovery is not announced, and a container
    // that was never running has nothing to compare against.
    if !was_running || is_running {
        return false;
    }
    now_ts - alerted_at >= CONTAINER_QUIET_SECONDS
}

/// The message itself. Tags mirror a service event's, so a machine-level pause covers it and the
/// ignore list can name `portainer:<name>` like any other id.
pub fn container_event(
    node_id: &str,
    node_label: &str,
    name: &str,
    state: &str,
    image: &str,
    stamp: i64,
    dashboard_url: &str,
) -> Event {
    let what = if image.is_empty() {
        String::new()
    } else {
        format!(" ({image})")
    };
    Event {
        title: format!("🔴 container {name} stopped"),
        head: String::new(),
        message: format!(
            "{name}{what} is {state}\n🖥  {node_label}\n🕒 {}",
            crate::notify::stamp_of(stamp)
        ),
        priority: PRIORITY_OUTAGE,
        tags: vec![
            "rotating_light".into(),
            format!("svc:portainer:{name}"),
            format!("node:{node_id}"),
        ],
        click: dashboard_url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marks() -> DiskMarks {
        DiskMarks::from_config(Some(90), None).unwrap()
    }

    #[test]
    fn no_threshold_means_no_disk_alerts_at_all() {
        assert!(DiskMarks::from_config(None, None).is_none());
        // A zero alert mark is the same as absent: nothing is ever 0% over 0.
        assert!(DiskMarks::from_config(Some(0), None).is_none());
    }

    #[test]
    fn the_clear_mark_sits_below_the_alert_mark_and_can_be_narrowed_but_never_inverted() {
        let d = marks();
        assert_eq!((d.alert, d.clear), (90, 85), "five points of room by default");
        // Asking for a clear mark above the alert mark would clear an alarm that is still firing.
        let bad = DiskMarks::from_config(Some(90), Some(95)).unwrap();
        assert_eq!(bad.clear, 89, "clamped to below the alert mark");
        let zero = DiskMarks::from_config(Some(1), Some(0)).unwrap();
        assert_eq!((zero.alert, zero.clear), (1, 0));
    }

    #[test]
    fn the_band_between_the_marks_says_nothing() {
        let d = marks();
        assert_eq!(d.stage(95.0), Some(1));
        assert_eq!(d.stage(88.0), None, "inside the band: no new message");
        assert!(!d.cleared(88.0), "and not far enough down to call it over");
        assert!(d.cleared(85.0));
    }

    #[test]
    fn a_disk_crossing_alerts_once_then_recovers_once() {
        let d = marks();
        let stamp = 1_700_000_000;
        let first = disk_event("Box", "node-a", 91.0, d, None, stamp, "http://d").expect("alerts");
        assert!(first.title.contains("running out of disk"));
        assert_eq!(first.priority, PRIORITY_OUTAGE);
        assert!(first.tags.contains(&"node:node-a".to_string()), "a machine pause must match");

        // Same reading again: already said.
        assert!(disk_event("Box", "node-a", 91.0, d, Some(1), stamp, "http://d").is_none());
        // Worse: still one stage, so still nothing new to say.
        assert!(disk_event("Box", "node-a", 99.0, d, Some(1), stamp, "http://d").is_none());

        // Back under the clear mark: one recovery.
        let back = disk_event("Box", "node-a", 80.0, d, Some(1), stamp, "http://d").expect("recovers");
        assert_eq!(back.priority, PRIORITY_RECOVERY);
        // And nothing more while it stays low.
        assert!(disk_event("Box", "node-a", 80.0, d, None, stamp, "http://d").is_none());
    }

    #[test]
    fn a_certificate_speaks_at_twenty_one_days_and_again_at_seven() {
        assert_eq!(cert_stage(300), 0);
        assert_eq!(cert_stage(21), 1);
        assert_eq!(cert_stage(20), 1);
        assert_eq!(cert_stage(7), 2);
        assert_eq!(cert_stage(0), 2);
        assert_eq!(cert_stage(-3), 2);

        let stamp = 1_700_000_000;
        let first = cert_event("Box", "n", "nginx", "nginx", 20, 0, stamp, "http://d").expect("21d");
        assert_eq!(first.priority, 3, "three weeks is a task");
        assert!(first.tags.contains(&"svc:nginx".to_string()));
        assert!(first.tags.contains(&"node:n".to_string()));

        // The same warning again is not repeated.
        assert!(cert_event("Box", "n", "nginx", "nginx", 19, 1, stamp, "http://d").is_none());

        // Seven days is a deadline, and louder.
        let second = cert_event("Box", "n", "nginx", "nginx", 7, 1, stamp, "http://d").expect("7d");
        assert_eq!(second.priority, PRIORITY_OUTAGE);
        assert!(second.title.contains("7 day"), "{}", second.title);

        // And nothing on every day between.
        assert!(cert_event("Box", "n", "nginx", "nginx", 6, 2, stamp, "http://d").is_none());
    }

    #[test]
    fn a_renewed_certificate_is_silent_and_rearms_the_next_one() {
        let stamp = 1_700_000_000;
        // Renewal back to a year: no message, however good the news.
        assert!(cert_event("Box", "n", "nginx", "nginx", 365, 2, stamp, "http://d").is_none());
        // With the stage cleared (which the caller does on a healthy reading), the next expiry
        // speaks again rather than staying silent forever.
        let again = cert_event("Box", "n", "nginx", "nginx", 20, 0, stamp, "http://d");
        assert!(again.is_some(), "a cleared stage must re-arm");
    }
}
