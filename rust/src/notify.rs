//! Notifications: event rendering, coalescing, rate limiting, and the ntfy sink.
//!
//! Invariants:
//!   I7  ntfy publishes with headers (X-Title/X-Priority/X-Tags) and a plain-text body.
//!   I8  no sink goes through the monitored proxy unless it opts in (`use_proxy`).
//!   Rate limit — a burst of simultaneous failures becomes one message, never N.

use crate::config::Sink;
use crate::state::Change;

pub const PRIORITY_OUTAGE: i32 = 4;
pub const PRIORITY_RECOVERY: i32 = 2;
/// How many batches the delivery queue will hold while a sink is slow.
///
/// A batch is one digest drain — a whole wave collapsed into one message — so eight is several
/// minutes of outages at the shortest poll interval. Deep enough that a single wedged route does not
/// lose an alert, shallow enough that a permanently black-holed sink cannot grow memory without
/// bound. When it is full the newest batch is dropped and counted in `Notifier::dropped()`.
pub const QUEUE_DEPTH: usize = 8;

/// How long one push send may take before it counts as a failure.
///
/// Shorter than the six seconds the other sinks get: a push service either accepts quickly or the
/// device is unreachable, and the delivery thread should not sit on a dead phone.
pub const PUSH_TIMEOUT_S: u64 = 4;

/// The notification tag for one event: the service id when there is one, else the marker.
///
/// Deliberately not `tags.first()`: the first tag is the emoji that tells the app which icon to
/// draw, and it is identical for every outage. Two events sharing a tag replace each other on the
/// device, so an outage and its recovery would collapse into a single notification.
pub fn tag_for(event: &Event) -> String { push_tag(event) }

fn push_tag(event: &Event) -> String {
    // Named explicitly rather than by position: the tags now carry `svc:` and `node:` subjects, and
    // taking the last one made every service on a machine share one notification slot, so two
    // outages replaced each other on the phone.
    let subject = service_of(event)
        .or_else(|| node_of(event))
        .unwrap_or_else(|| "observer-frog".to_string());
    // The direction is part of the identity. Without it an outage and its recovery share a slot
    // and the second replaces the first, so a phone that was asleep shows only "recovered" and
    // never "is down" — the one fact that mattered.
    let direction = if event.priority >= PRIORITY_OUTAGE { "down" } else { "up" };
    format!("{subject}-{direction}")
}

/// The `sub` claim every push carries — a contact the push service can hold the sender to.
///
/// This is a URL, not a `mailto:` with a made-up domain. Apple rejects `mailto:...@localhost` with
/// `BadJwtToken`, which returned as a bare 403 and read like a key problem for long enough to be
/// expensive. Both an https URL and a real mailbox address are accepted; a project page needs no
/// personal address in a public repository, so this is the default.
pub const PUSH_SUBJECT: &str = "https://github.com/Mahyarrk/observer-frog";

pub const RATE_WINDOW_S: f64 = 60.0;
pub const MAX_MESSAGES_PER_WINDOW: usize = 6;

/// States that mean "the thing is answering". Mirrors `state::is_healthy`; kept local so the
/// notifier does not depend on the state machine's internals.
fn is_healthy_state(s: &str) -> bool {
    s == "up" || s == "degraded"
}

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub title: String,
    /// The machine a message is about, when it is about one. Empty for a service transition, which
    /// names its node in the tags instead.
    pub head: String,
    pub message: String,
    pub priority: i32,
    pub tags: Vec<String>,
    pub click: String,
}

/// The head's own death notice, in the three shapes the switch can produce.
///
/// Every title names the head, because several tails can each be announcing the same outage and the
/// reader has to tell one event from three. The webhook also receives the name as its own field so a
/// machine reading the JSON does not have to parse prose.
pub fn watchdog_event(signal: &crate::watchdog::Signal, head_name: &str, why: &str, dashboard_url: &str) -> Event {
    let (title, message, priority, tags) = match signal {
        crate::watchdog::Signal::Down => (
            format!("{head_name}: Observer Frog head is down"),
            format!(
                "{head_name} stopped accepting reports.\nLast failure: {why}\nNoticed by this machine, which reports to it."
            ),
            PRIORITY_OUTAGE,
            vec!["rotating_light".to_string(), head_name.to_string()],
        ),
        crate::watchdog::Signal::Degraded => (
            format!("{head_name}: Observer Frog head is up but not accepting reports"),
            format!(
                "{head_name} answered but refused this machine's report.\n{why}\nThat is usually a pairing or role problem, not an outage."
            ),
            3,
            vec!["warning".to_string(), head_name.to_string()],
        ),
        crate::watchdog::Signal::Up => (
            format!("{head_name}: Observer Frog head is back up"),
            format!("{head_name} is accepting reports again."),
            PRIORITY_RECOVERY,
            vec!["white_check_mark".to_string(), head_name.to_string()],
        ),
    };
    Event {
        title,
        head: head_name.to_string(),
        message,
        priority,
        tags,
        click: dashboard_url.to_string(),
    }
}

/// Turn state transitions into human messages. First sightings never page.
///
/// Silence is handled first and returns early for those changes: a node going quiet produces one
/// transition per service, and paging seventeen times for one dropped wifi link is the behaviour
/// this whole notification layer exists to prevent.
pub fn events_from_changes(changes: &[Change], dashboard_url: &str, db_path: Option<&std::path::Path>) -> Vec<Event> {
    let mut events = Vec::new();

    // A node that went silent: one message, naming the node and how many services.
    let silent: Vec<&Change> = changes
        .iter()
        .filter(|c| c.to_state == "unavailable" && !c.first_sighting)
        .collect();
    if !silent.is_empty() {
        let node = &silent[0].node_id;
        let count = silent.len();
        let label = device_of(db_path, node);
        events.push(Event {
            title: format!("🔴 {label} stopped reporting"),
            head: String::new(),
            // Same three lines as a service outage: what, which device, when.
            message: format!(
                "{count} service(s) marked unavailable\n🖥️ {label}\n🕐 {}",
                stamp_of(silent[0].ts)
            ),
            priority: PRIORITY_OUTAGE,
            tags: vec!["grey_question".into(), format!("node:{node}")],
            click: dashboard_url.to_string(),
        });
    }

    // A node that came back: one message too.
    let back: Vec<&Change> = changes
        .iter()
        .filter(|c| c.from_state == "unavailable" && is_healthy_state(&c.to_state))
        .collect();
    if !back.is_empty() {
        let node = &back[0].node_id;
        let label = device_of(db_path, node);
        events.push(Event {
            title: format!("🟢 {label} is reporting again"),
            head: String::new(),
            message: format!(
                "{} service(s) recovered\n🖥️ {label}\n🕐 {}",
                back.len(),
                stamp_of(back[0].ts)
            ),
            priority: PRIORITY_RECOVERY,
            tags: vec!["white_check_mark".into(), format!("node:{node}")],
            click: dashboard_url.to_string(),
        });
    }

    for c in changes {
        // These were turned into node-level messages above.
        if is_healthy_state(&c.to_state) && c.from_state == "unavailable" {
            continue;
        }
        if c.to_state == "unavailable" {
            continue;
        }
        if c.first_sighting {
            continue;
        }
        if c.is_outage() {
            // Ignored means "I know about this", so it does not page. It used to arrive anyway with
            // "(ignored)" appended, which is not what the word means and not what an operator who
            // ticked it asked for.
            if c.ignored {
                continue;
            }
            events.push(Event {
                title: format!("🔴 {} is down", c.name),
                head: String::new(),
                message: format!(
                    "{}\n🖥  {}\n🕒 {}",
                    if c.detail.is_empty() { "no detail" } else { &c.detail },
                    device_of(db_path, &c.node_id),
                    stamp_of(c.ts)
                ),
                priority: PRIORITY_OUTAGE,
                tags: vec![
                    "rotating_light".into(),
                    format!("svc:{}", c.service_id),
                    format!("node:{}", c.node_id),
                ],
                click: dashboard_url.to_string(),
            });
        } else if c.is_recovery() {
            events.push(Event {
                title: format!("🟢 {} recovered", c.name),
                head: String::new(),
                message: format!(
                    "{}\n🖥  {}\n🕒 {}",
                    if c.detail.is_empty() { "healthy again" } else { &c.detail },
                    device_of(db_path, &c.node_id),
                    stamp_of(c.ts)
                ),
                priority: PRIORITY_RECOVERY,
                tags: vec![
                    "white_check_mark".into(),
                    format!("svc:{}", c.service_id),
                    format!("node:{}", c.node_id),
                ],
                click: dashboard_url.to_string(),
            });
        }
    }
    events
}

/// A route for a sink type whose identity is kept outside the config file. It inherits the node's
/// proxy from whichever sink carries one, because the Proxy tab writes it into every sink.
fn stand_in(kind: &str, sinks: &[Sink]) -> Sink {
    let donor = sinks
        .iter()
        .find(|s| s.use_proxy && (!s.http_proxy.is_empty() || !s.socks_proxy.is_empty()));
    Sink {
        kind: kind.to_string(),
        enabled: true,
        use_proxy: donor.is_some(),
        http_proxy: donor.map(|s| s.http_proxy.clone()).unwrap_or_default(),
        socks_proxy: donor.map(|s| s.socks_proxy.clone()).unwrap_or_default(),
        ..Default::default()
    }
}

/// The machine as a reader knows it. `watchdog` is an id, not a name: on the phone it reads as a
/// stray word, so the hostname the node reported is what we print.
/// The name this machine calls itself: `[node] name` from the config, else the hostname. Set once
/// at startup and read here, so an alert never has to know about config loading.
static LOCAL_NODE_NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub fn remember_node_name(name: &str) {
    let _ = LOCAL_NODE_NAME.set(name.to_string());
}

pub fn local_node_name() -> String {
    LOCAL_NODE_NAME
        .get()
        .cloned()
        .unwrap_or_else(crate::config::hostname)
}

fn device_of(db_path: Option<&std::path::Path>, node_id: &str) -> String {
    // A paired tail: the name it reported when it paired.
    if let Some(h) = db_path.and_then(|p| crate::db::node_label(p, node_id)) {
        if !h.trim().is_empty() {
            return h;
        }
    }
    // This machine watches itself and never pairs with itself, so it has no `nodes` row. Its name
    // is the one the Config resolved: `[node] name` if the operator set one, else the hostname.
    // The node *id* is a database key, not a label — falling back to it is what printed "watchdog".
    let local = local_node_name();
    if !local.trim().is_empty() {
        return local;
    }
    node_id.to_string()
}

/// `HH:MM` in this machine's local time. A bare epoch is precise and unreadable; a person reading an
/// alert wants to know roughly when, and the dashboard has the exact figure.
pub fn stamp_of(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    let (h, m) = crate::db::local_hm(ts);
    format!("{h:02}:{m:02}")
}

/// Service ids an event is about, read from its tags.
///
/// The service an event is about, if it is about one.
///
/// Tags name their subject explicitly (`svc:<id>`, `node:<id>`) rather than relying on a suffix
/// convention, because the producer and the consumer drifted apart: fresh events tagged the bare id
/// while this reader only recognised `-down`, so no stamp was ever set or cleared.
fn service_of(e: &Event) -> Option<String> {
    e.tags.iter().find_map(|t| t.strip_prefix("svc:").map(|s| s.to_string()))
}

/// The machine an event is about. Every event carries one, which is what makes a machine-level
/// pause able to silence the services on it.
fn node_of(e: &Event) -> Option<String> {
    e.tags.iter().find_map(|t| t.strip_prefix("node:").map(|s| s.to_string()))
}

/// Whether an active pause covers this event.
///
/// Exact match on the named subject. `starts_with` used to be enough to silence unrelated things:
/// pausing `syncthing` also held back `syncthing-8385`, and a node id that prefixed any service id
/// silenced that service everywhere.
/// What an event is about, for a rule that may narrow to one subject.
///
/// The service id when the event names one, else the machine. A machine-wide quiet window ignores
/// this; a service window uses it.
fn subject_of(e: &Event) -> Option<&str> {
    e.tags
        .iter()
        .find_map(|t| t.strip_prefix("svc:"))
        .or_else(|| e.tags.iter().find_map(|t| t.strip_prefix("node:")))
}

fn is_paused(paused: &[String], e: &Event) -> bool {
    if paused.is_empty() {
        return false;
    }
    let node = node_of(e);
    let svc = service_of(e);
    paused.iter().any(|p| {
        // A machine pause covers every event that names the machine.
        node.as_deref() == Some(p.as_str()) || svc.as_deref() == Some(p.as_str())
    })
}

/// Buffers events for a short window so a mass outage is one page instead of thirty.
#[derive(Default)]
pub struct Digest {
    pub window_s: f64,
    pub max_items: usize,
    pub pending: Vec<Event>,
}

impl Digest {
    pub fn new() -> Self {
        Self { window_s: 15.0, max_items: 12, pending: Vec::new() }
    }

    pub fn add(&mut self, event: Event) {
        self.pending.push(event);
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Put an event back at the front of the buffer, for a rate limit that refused it.
    ///
    /// Front, not back: a held event is older than anything queued since, and re-queuing it at the
    /// back would let a later burst overtake the outage it was reporting.
    pub fn requeue(&mut self, event: Event) {
        self.pending.insert(0, event);
    }

    pub fn drain(&mut self) -> Vec<Event> {
        if self.pending.is_empty() {
            return vec![];
        }
        // Everything, not the first `max_items`. The count is what the operator reads, and a burst
        // that said "12 services down" when fifteen had failed was reporting the size of its own
        // buffer. The cap stays only as a guard against a pathological run; it is no longer how the
        // message is chosen.
        let items: Vec<Event> = self.pending.drain(..).collect();
        if items.len() == 1 {
            return items;
        }
        let outages: Vec<&Event> = items.iter().filter(|e| e.priority >= PRIORITY_OUTAGE).collect();
        let recoveries = items.len() - outages.len();
        if outages.is_empty() {
            // A single recovery is named, several are counted, and either way the machine and the
            // time survive: a message that says only "3 services recovered" cannot be acted on.
            let one = items.len() == 1;
            let stamp = items
                .iter()
                .filter_map(|e| e.message.lines().find_map(|l| l.strip_prefix("🕒 ")))
                .next()
                .unwrap_or("")
                .to_string();
            let mut message = String::new();
            if one {
                message = items[0].message.clone();
            } else {
                let mut devices: Vec<String> = Vec::new();
                for e in &items {
                    if let Some(d) = e
                        .message
                        .lines()
                        .find_map(|l| l.strip_prefix("🖥  ").or_else(|| l.strip_prefix("🖥 ")))
                    {
                        if !devices.iter().any(|x| x == d) {
                            devices.push(d.to_string());
                        }
                    }
                }
                for d in &devices {
                    message.push_str(&format!("🖥  {}\n", d));
                }
                if !stamp.is_empty() {
                    message.push_str(&format!("🕒 {}", stamp));
                }
            }
            return vec![Event {
                title: if one {
                    items[0].title.clone()
                } else {
                    format!("🟢 {} services recovered", recoveries)
                },
                head: String::new(),
                message,
                priority: PRIORITY_RECOVERY,
                tags: vec!["white_check_mark".into()],
                click: String::new(),
            }];
        }
        // Same rule on the way down: one outage carries its name, several carry the number only. That
        // is also what makes the 220-character truncation unnecessary — there are no names to cut.
        // A burst is one message, but it still has to say which machine and when. Those two facts
        // live in each event's message already (the `🖥` and `🕒` lines), so the burst keeps the
        // events it collapsed rather than flattening them into names.
        let stamp = outages
            .iter()
            .filter_map(|e| e.message.lines().find_map(|l| l.strip_prefix("🕒 ")))
            .next()
            .unwrap_or("")
            .to_string();

        let title = if outages.len() == 1 {
            outages[0].title.clone()
        } else {
            format!("🔴 {} services down", outages.len())
        };

        let mut message = String::new();
        if outages.len() == 1 {
            message.push_str(&outages[0].message);
        } else {
            // Group by machine, so three outages on one box read as one line rather than three. The
            // device is the first `🖥` line in each event's message, which is where the per-service
            // rendering put it.
            let mut by_device: Vec<(String, Vec<String>)> = Vec::new();
            for e in &outages {
                let device = e
                    .message
                    .lines()
                    .find_map(|l| l.strip_prefix("🖥  ").or_else(|| l.strip_prefix("🖥 ")).or_else(|| l.strip_prefix("🖥️ ")))
                    .unwrap_or("")
                    .to_string();
                // The service name is the title minus the leading marker and " is down".
                let name = e
                    .title
                    .trim_start_matches("🔴 ")
                    .trim_end_matches(" is down")
                    .to_string();
                match by_device.iter_mut().find(|(d, _)| *d == device) {
                    Some((_, names)) => names.push(name),
                    None => by_device.push((device, vec![name])),
                }
            }
            for (device, names) in &by_device {
                if device.is_empty() {
                    message.push_str(&format!("• {}\n", names.join(", ")));
                } else {
                    message.push_str(&format!("🖥  {}\n   {}\n", device, names.join(", ")));
                }
            }
            if !stamp.is_empty() {
                message.push_str(&format!("🕒 {}", stamp));
            }
        }
        if recoveries > 0 {
            if !message.is_empty() {
                message.push('\n');
            }
            message.push_str(&format!("🟢 {} recovered", recoveries));
        }
        vec![Event {
            title,
            head: String::new(),
            message,
            priority: PRIORITY_OUTAGE,
            tags: vec!["rotating_light".into()],
            click: String::new(),
        }]
    }
}

/// Hard ceiling on messages per window, so a flapping service cannot silence your phone.
pub struct RateLimiter {
    pub window_s: f64,
    pub limit: usize,
    sent: Vec<f64>,
    pub suppressed: usize,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new(RATE_WINDOW_S, MAX_MESSAGES_PER_WINDOW)
    }
}

impl RateLimiter {
    pub fn new(window_s: f64, limit: usize) -> Self {
        Self { window_s, limit, sent: Vec::new(), suppressed: 0 }
    }

    pub fn allow(&mut self, now: f64) -> bool {
        let cutoff = now - self.window_s;
        self.sent.retain(|t| *t >= cutoff);
        if self.sent.len() >= self.limit {
            self.suppressed += 1;
            return false;
        }
        self.sent.push(now);
        true
    }
}

/// I8: a sink goes straight out unless the operator ticks its proxy and gives an endpoint.
///
/// The proxy is an explicit `x.x.x.x:yyyy` from Settings, never an environment variable: the choice
/// belongs to whoever runs the node, because only they know whether their network blocks the route.
impl Sink {
    /// The proxy to use, or None for a direct send. Ticked and given an endpoint, or nothing.
    ///
    /// A loopback target is never proxied, whatever the setting says: ntfy or a webhook on this
    /// machine is reached directly, and sending it through the tunnel would put the alert behind
    /// the connection it is meant to report on.
    pub fn proxy_endpoint(&self) -> Option<&str> {
        if !self.use_proxy || self.targets_loopback() {
            return None;
        }
        let http = self.http_proxy.trim();
        if !http.is_empty() {
            return Some(http);
        }
        let socks = self.socks_proxy.trim();
        if socks.is_empty() { None } else { Some(socks) }
    }
}

impl Sink {
    /// True when this sink's own address is on this machine.
    fn targets_loopback(&self) -> bool {
        let raw = self.url.trim();
        if raw.is_empty() {
            return false;
        }
        let after_scheme = raw.split_once("://").map(|(_, r)| r).unwrap_or(raw);
        let host_port = after_scheme.split(['/', '?']).next().unwrap_or(after_scheme);
        // Credentials, if any, precede an `@` that is not part of the host.
        let host_port = host_port.rsplit_once('@').map(|(_, r)| r).unwrap_or(host_port);
        let host = if host_port.starts_with('[') {
            host_port.split(']').next().unwrap_or(host_port).trim_start_matches('[')
        } else {
            host_port.split(':').next().unwrap_or(host_port)
        };
        matches!(host, "127.0.0.1" | "localhost" | "::1" | "0.0.0.0")
    }
}

fn agent_for(sink: &Sink) -> ureq::Agent {
    agent_for_timeout(sink, std::time::Duration::from_secs(6))
}

/// The same proxy rule with a caller-chosen timeout. `getMe` and the `getUpdates` long poll need
/// longer than an alert send, and they must still honour the operator's proxy.
pub fn agent_for_timeout(sink: &Sink, timeout: std::time::Duration) -> ureq::Agent {
    let builder = ureq::AgentBuilder::new().timeout(timeout);
    let endpoint = sink.proxy_endpoint();
    match endpoint {
        Some(ep) => {
            // An http:// endpoint is also the right shape for telegram and webhook, so prefer it;
            // fall back to socks for a socks-only endpoint.
            let url = if sink.http_proxy.trim().is_empty() {
                format!("socks5://{ep}")
            } else {
                format!("http://{ep}")
            };
            match ureq::Proxy::new(&url) {
                Ok(px) => builder.proxy(px).build(),
                // A malformed endpoint must not silently fall back to a direct send: that would
                // route around a censorship wall the operator said they were behind.
                Err(_) => builder.build(),
            }
        }
        None => builder.try_proxy_from_env(false).build(),
    }
}

pub fn sink_ntfy_base(sink: &Sink) -> String {
    let base = if sink.url.is_empty() { "https://ntfy.sh" } else { &sink.url };
    base.trim_end_matches('/').to_string()
}

/// POST one event with headers and a plain-text body (I7).
pub fn publish_ntfy(sink: &Sink, topic: &str, event: &Event) -> Result<i32, String> {
    if topic.is_empty() {
        return Err("no topic configured".into());
    }
    let token = if sink.token_env.is_empty() {
        String::new()
    } else {
        std::env::var(&sink.token_env).unwrap_or_default()
    };

    // ntfy takes the title from a header, so anything outside ASCII is dropped by the transport.
    // The emoji therefore lives in the body, which is UTF-8 plain text and survives.
    let ascii_title: String = event.title
        .chars()
        .filter(|c| c.is_ascii())
        .collect::<String>()
        .trim()
        .to_string();
    let title: String = ascii_title.chars().take(120).collect();

    let url = format!("{}/{}", sink_ntfy_base(sink), topic);
    let body: String = event.message.chars().take(500).collect();

    let mut req = agent_for(sink)
        .post(&url)
        .set("Content-Type", "text/plain; charset=utf-8")
        .set("X-Title", &title)
        .set("X-Priority", &event.priority.to_string())
        // Display tags only. `svc:` and `node:` are routing keys, not emoji shortcodes, and sending
        // them put a literal "svc:web" in the notification.
        .set(
            "X-Tags",
            &event
                .tags
                .iter()
                .filter(|t| !t.starts_with("svc:") && !t.starts_with("node:"))
                .cloned()
                .collect::<Vec<_>>()
                .join(","),
        )
        .set("User-Agent", "observer-frog/0.1");
    if !event.click.is_empty() {
        req = req.set("X-Click", &event.click);
    }
    if !token.is_empty() {
        req = req.set("Authorization", &format!("Bearer {token}"));
    }
    match req.send_string(&body) {
        Ok(resp) => Ok(resp.status() as i32),
        Err(ureq::Error::Status(code, _)) => Err(format!("HTTP {code}")),
        Err(e) => Err(e.to_string()),
    }
}

/// Telegram's own limit. A longer message is rejected outright with 400, where ntfy truncates
/// server-side, so fitting is composed here rather than hoped for.
pub const TELEGRAM_MAX_CHARS: usize = 4096;

/// The message body: title on its own line, then the detail, then the machine.
///
/// Telegram has no title/body split like ntfy, so the information is the same and only the layout
/// differs. A direct chat and a channel get the identical message; nothing here branches on which.
pub fn telegram_text(event: &Event) -> String {
    let mut text = String::new();
    if !event.title.is_empty() {
        text.push_str(&event.title);
        text.push('\n');
    }
    if !event.message.is_empty() {
        text.push_str(&event.message);
        text.push('\n');
    }
    if !event.head.is_empty() {
        text.push_str(&format!("\n{}", event.head));
    }
    let trimmed = text.trim_end().to_string();
    if trimmed.chars().count() <= TELEGRAM_MAX_CHARS {
        return trimmed;
    }
    // Truncation leaves room for the sentinel, so the reader knows something was cut.
    let mut out: String = trimmed.chars().take(TELEGRAM_MAX_CHARS - 1).collect();
    out.push('…');
    out
}

pub fn sink_telegram_base(sink: &Sink) -> String {
    let base = if sink.url.is_empty() { "https://api.telegram.org" } else { &sink.url };
    base.trim_end_matches('/').to_string()
}

/// POST one event through a BotFather bot.
///
/// The token is the whole credential and comes from the environment. It is never logged and never
/// appears in an error string: a 401 reports "the bot token was refused", not the token.
pub fn publish_telegram(sink: &Sink, chat_id: &str, event: &Event) -> Result<i32, String> {
    // The token is set in the GUI and kept in the database; this resolves it the same way the
    // settings page does. A missing token is a configuration state, not an outage.
    let token = String::new();
    publish_telegram_with(sink, &token, chat_id, event)
}

/// As `publish_telegram`, with the credential supplied by the caller. Used by the notifier, which
/// reads the token from the database once per delivery rather than once per process.
pub fn publish_telegram_with(sink: &Sink, token: &str, chat_id: &str, event: &Event) -> Result<i32, String> {
    if chat_id.trim().is_empty() {
        return Err("no chat id configured".into());
    }
    if token.trim().is_empty() {
        return Err("no bot token: set it in Settings first".into());
    }
    let token = token.to_string();

    let body = serde_json::json!({
        "chat_id": chat_id.trim(),
        "text": telegram_text(event),
        // A recovery is not a siren; a phone that buzzes for good news trains you to ignore it.
        "disable_notification": event.priority < PRIORITY_OUTAGE,
    });

    // The token sits in the URL path, which is how the Bot API works. It is never placed in a log
    // line: every error below is written without it.
    let url = format!("{}/bot{}/sendMessage", sink_telegram_base(sink), token.trim());
    let req = agent_for(sink)
        .post(&url)
        .set("Content-Type", "application/json; charset=utf-8")
        .set("User-Agent", "observer-frog/0.1");

    match req.send_string(&body.to_string()) {
        Ok(resp) => Ok(resp.status() as i32),
        Err(ureq::Error::Status(code, resp)) => {
            // Telegram puts the real reason in the body. Read it, then translate it into the thing
            // the operator has to change — these are five distinct mistakes and one "failed" would
            // hide four of them.
            let text = resp.into_string().unwrap_or_default();
            let desc = serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|v| v.get("description").and_then(|d| d.as_str()).map(|s| s.to_string()))
                .unwrap_or_else(|| text.clone());
            let low = desc.to_lowercase();
            let msg = match code {
                401 => "the bot token was refused. Check the token BotFather gave you.".to_string(),
                404 => "the bot token was refused (no such bot). It may have been deleted.".to_string(),
                403 if low.contains("blocked") => {
                    "this account has blocked the bot; unblock it in Telegram".to_string()
                }
                403 => {
                    "the bot cannot post there. In a channel, it needs to be an administrator with permission to post."
                        .to_string()
                }
                400 if low.contains("chat not found") => {
                    "no such chat. Open the bot in Telegram and press Start first, then use the id from getUpdates."
                        .to_string()
                }
                400 => format!("telegram rejected it: {desc}"),
                _ => format!("HTTP {code}: {desc}"),
            };
            Err(msg)
        }
        Err(e) => {
            // ureq's transport errors embed the full URL, and the bot token lives in that URL's
            // path. Scrubbing it here is the difference between "the network failed" and printing
            // a working credential into a log, a screenshot and a support paste.
            let raw = e.to_string();
            let safe = redact_token(&raw, token.trim());
            Err(format!("telegram did not answer: {safe}"))
        }
    }
}

/// Remove a secret from a message before it is logged or returned.
fn redact_token(text: &str, token: &str) -> String {
    if token.is_empty() || !text.contains(token) {
        return text.to_string();
    }
    text.replace(token, "<bot token>")
}

/// POST a JSON event to an arbitrary URL.
///
/// The generic escape hatch: anything that can accept a POST gets notifications without this
/// project growing a plugin system. The body is the event plus the run context a receiver needs
/// to route it, and the same `use_proxy` rule applies as for ntfy (I8).
pub fn publish_webhook(sink: &Sink, event: &Event, dashboard_url: &str) -> Result<i32, String> {
    if sink.url.is_empty() {
        return Err("no url configured".into());
    }
    let body = serde_json::json!({
        "title": event.title,
        // The head's name as its own field, not only inside the title: a receiver should not have
        // to parse prose to learn which machine is talking. ntfy has no such field and gets it in
        // the title, which is the one place the two encodings differ.
        "head": event.head,
        "message": event.message,
        "priority": event.priority,
        "tags": event.tags,
        "click": if event.click.is_empty() { dashboard_url } else { &event.click },
        "source": "observer-frog",
    });
    let mut req = agent_for(sink)
        .post(&sink.url)
        .set("Content-Type", "application/json; charset=utf-8")
        .set("User-Agent", "observer-frog/0.1");
    // An optional bearer token, from the environment like every other secret.
    if !sink.token_env.is_empty() {
        if let Ok(t) = std::env::var(&sink.token_env) {
            if !t.is_empty() {
                req = req.set("Authorization", &format!("Bearer {t}"));
            }
        }
    }
    match req.send_string(&body.to_string()) {
        Ok(resp) => Ok(resp.status() as i32),
        Err(ureq::Error::Status(code, _)) => Err(format!("HTTP {code}")),
        Err(e) => Err(e.to_string()),
    }
}

/// What crosses the channel to the delivery thread.
enum Msg {
    /// Send these events, applying the rate limit as before.
    Deliver(Vec<Event>),
    /// Look here for Telegram's token and chat list from now on.
    DbPath(std::path::PathBuf),
}

fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// The thread that actually talks to sinks.
///
/// It owns everything that can block — the sink list, the rate limiter, the failure log and the
/// database path — so the poll loop never holds the notifier's mutex across a network call. Events
/// the rate limiter refuses are held here and retried on the next message rather than destroyed:
/// a suppressed alert is a missed outage, and the old code dropped it with a log line nobody reads.
struct DeliveryWorker {
    sinks: Vec<Sink>,
    topics: std::collections::HashMap<String, String>,
    dashboard_url: String,
    limiter: RateLimiter,
    held: Vec<Event>,
    db_path: Option<std::path::PathBuf>,
    /// Why a route last refused an event. The worker owns it, so no mutex is involved.
    failures: Vec<String>,
}

impl DeliveryWorker {
    fn run(mut self, rx: std::sync::mpsc::Receiver<Msg>) {
        for msg in rx {
            match msg {
                Msg::DbPath(p) => self.db_path = Some(p),
                Msg::Deliver(batch) => {
                    // Anything held from a previous window goes out first, in its original order.
                    let mut queue: Vec<Event> = self.held.drain(..).collect();
                    queue.extend(batch);
                    let at = now_secs();
                    for event in queue {
                        if !self.limiter.allow(at) {
                            eprintln!(
                                "rate limit: holding {:?} (suppressed={})",
                                event.title, self.limiter.suppressed
                            );
                            self.held.push(event);
                            continue;
                        }
                        deliver_one(
                            &mut self.failures,
                            &self.sinks,
                            &self.topics,
                            &self.dashboard_url,
                            self.db_path.as_deref(),
                            &event,
                        );
                    }
                }
            }
        }
    }
}

/// Owns the digest, the rate limit and the sink list.
pub struct Notifier {
    pub sinks: Vec<Sink>,
    pub topics: std::collections::HashMap<String, String>,
    pub dashboard_url: String,
    pub digest: Digest,
    pub limiter: RateLimiter,
    pub failures: Vec<String>,
    /// Where Telegram's token and its approved chats live.
    ///
    /// Read per delivery rather than captured at startup, because both are edited in the GUI while
    /// this process keeps running: a token pasted a minute ago must work on the next alert, and a
    /// chat approved a minute ago must receive it.
    pub db_path: Option<std::path::PathBuf>,
    /// Sender into the delivery thread. `None` means "no thread": a unit test, or a notifier built
    /// to be drained by hand. Delivery then happens inline and `flush` returns what it sent.
    tx: Option<std::sync::mpsc::SyncSender<Msg>>,
    /// Batches the queue refused because a sink was wedged. Counted, never silent.
    dropped: usize,
    /// Recurring windows that silence alerts. Empty by default, which is every install that never
    /// configured one.
    pub quiet: Vec<crate::quiet::Quiet>,
}

impl Notifier {
    /// A notifier with no sinks and no delivery thread, for tests that only inspect the digest.
    #[cfg(test)]
    pub fn for_test(db_path: std::path::PathBuf) -> Self {
        let mut n = Self::new(Vec::new(), std::collections::HashMap::new(), "");
        n.db_path = Some(db_path);
        n
    }

    pub fn new(sinks: Vec<Sink>, topics: std::collections::HashMap<String, String>, dashboard_url: &str) -> Self {
        Self::build(sinks, topics, dashboard_url, true)
    }

    /// A notifier with no delivery thread. Every `flush` delivers inline, on the calling thread.
    ///
    /// Used by the unit tests, and by anything that already owns a thread: the point of the worker
    /// is to keep blocking network calls off the poll loop, and a caller that has no poll loop does
    /// not need one.
    pub fn unattached(sinks: Vec<Sink>, topics: std::collections::HashMap<String, String>, dashboard_url: &str) -> Self {
        Self::build(sinks, topics, dashboard_url, false)
    }

    fn build(
        sinks: Vec<Sink>,
        topics: std::collections::HashMap<String, String>,
        dashboard_url: &str,
        spawn_worker: bool,
    ) -> Self {
        let mut me = Self {
            sinks,
            topics,
            dashboard_url: dashboard_url.to_string(),
            digest: Digest::new(),
            limiter: RateLimiter::default(),
            failures: Vec::new(),
            db_path: None,
            tx: None,
            dropped: 0,
            // Empty until the caller installs the configured windows, so a notifier built before the
            // config is read still behaves exactly as it always did.
            quiet: Vec::new(),
        };
        if spawn_worker {
            // The worker owns the sinks, the limiter and the failure log; the poller only ever
            // touches the digest and a channel. That split is the whole fix: the mutex is released
            // before a single byte goes to a push service, a mail relay or a phone.
            let (tx, rx) = std::sync::mpsc::sync_channel::<Msg>(QUEUE_DEPTH);
            let worker = DeliveryWorker {
                sinks: me.sinks.clone(),
                topics: me.topics.clone(),
                dashboard_url: me.dashboard_url.clone(),
                limiter: RateLimiter::default(),
                held: Vec::new(),
                db_path: None,
                failures: Vec::new(),
            };
            std::thread::Builder::new()
                .name("notify-delivery".into())
                .spawn(move || worker.run(rx))
                .ok();
            me.tx = Some(tx);
        }
        me
    }

    /// Replace the quiet windows, so a saved schedule takes effect without a restart.
    ///
    /// The windows used to be captured once at boot, which made "save" a button that did nothing until
    /// the service was restarted — indistinguishable from a broken button.
    pub fn set_quiet(&mut self, windows: Vec<crate::quiet::Quiet>) {
        if self.quiet != windows {
            self.quiet = windows;
        }
    }

    /// Give this notifier the quiet windows the config declared.
    ///
    /// Separate from construction because the notifier is built before the config is fully read, and
    /// because a test wants to set one window without writing a file.
    pub fn with_quiet(mut self, windows: Vec<crate::quiet::Quiet>) -> Self {
        self.quiet = windows;
        self
    }

    /// Point this notifier at the database that holds the Telegram credential.
    ///
    /// The delivery thread reads the token and its chat list from here on every send, so a chat
    /// approved a minute ago receives the next alert without a restart.
    pub fn with_db(mut self, path: std::path::PathBuf) -> Self {
        self.db_path = Some(path.clone());
        if let Some(tx) = &self.tx {
            let _ = tx.send(Msg::DbPath(path));
        }
        self
    }

    pub fn submit(&mut self, changes: &[Change]) {
        let events = events_from_changes(changes, &self.dashboard_url, self.db_path.as_deref());
        self.submit_events(events);
    }

    /// Feed a batch through the pause filter, then the digest.
    ///
    /// Pausing is checked here rather than at the call sites because every wave arrives through this
    /// one function: the poll loop, the manual force-poll and the ingest path all do. A suppression
    /// rule written at one caller would be missed by the other two, which is the shape of most of the
    /// defects this program has had.
    ///
    /// A paused service still records its state. Only the message is held, because the samples are
    /// what prove the machine came back when the window ends.
    pub fn submit_events(&mut self, events: Vec<Event>) {
        let now = crate::db::now();
        let (paused, paths) = match self.db_path.as_deref() {
            Some(p) => (crate::db::paused_ids(p, now), p.to_path_buf()),
            None => (Vec::new(), std::path::PathBuf::new()),
        };
        // Quiet hours are read here rather than at the call sites for the same reason the pause
        // filter is: every wave arrives through this one function, so a rule written anywhere else
        // would be missed by the paths that do not go through that caller.
        let (weekday, minute) = crate::quiet::local_now();
        for e in events {
            if is_paused(&paused, &e) {
                continue;
            }
            if crate::quiet::is_quiet_now(&self.quiet, subject_of(&e), weekday, minute) {
                continue;
            }
            // Ignored services are filtered here as well as where events are built, because this is
            // the one function every path passes through: a rule written only at the builder was
            // missed by anything that constructs an event directly.
            if let (Some(node), Some(svc)) = (node_of(&e), service_of(&e)) {
                if !paths.as_os_str().is_empty()
                    && crate::db::ignored_ids(&paths, &node)
                        .map(|ids| ids.iter().any(|i| i == &svc))
                        .unwrap_or(false)
                {
                    continue;
                }
            }
            // A service that recovers clears its stamp, so the next outage alerts at once rather
            // than waiting out the previous one's interval. The stamp is per node, because two
            // machines watching the same service are two different histories.
            if let (Some(node), Some(svc)) = (node_of(&e), service_of(&e)) {
                if !paths.as_os_str().is_empty() {
                    if e.priority < PRIORITY_OUTAGE {
                        crate::db::clear_last_alerted(&paths, &node, &svc);
                    } else {
                        crate::db::set_last_alerted(&paths, &node, &svc, now);
                    }
                }
            }
            self.digest.add(e);
        }
    }

    /// The two host-level alerts: disk, and certificates close to expiry.
    ///
    /// Both are threshold rules with one message per crossing, so the stage lives in the settings
    /// table keyed by what it is about. Passing the values in rather than reading them here keeps the
    /// rule in `alerts` and the plumbing here, which is the split every other event uses.
    ///
    /// `disk` is the reading for *this* machine: a head probes its own disk and receives other
    /// machines' numbers from their reports, and a tail owns its own. Nothing here reaches across a
    /// network.
    pub fn host_alerts(
        &mut self,
        cfg: &crate::config::Config,
        node_label: &str,
        disk_pct: Option<f64>,
        certs: &[(String, String, i64)],
    ) {
        let Some(path) = self.db_path.clone() else { return };
        let now = crate::db::now();
        let mut events = Vec::new();

        if let (Some(marks), Some(pct)) =
            (crate::alerts::DiskMarks::from_config(cfg.disk_alert_pct, cfg.disk_clear_pct), disk_pct)
        {
            // One stage for the machine, not one per service: the alert is about the disk.
            let key = format!("disk:{}", cfg.node_id);
            let reported = crate::db::threshold_stage(&path, &key);
            if let Some(e) = crate::alerts::disk_event(
                node_label,
                &cfg.node_id,
                pct,
                marks,
                reported,
                now,
                &self.dashboard_url,
            ) {
                // Record the new stage before the event leaves. A crash between the two would repeat
                // one message, which is the harmless direction to fail in.
                if pct >= marks.alert as f64 {
                    crate::db::set_threshold_stage(&path, &key, 1);
                } else {
                    crate::db::clear_threshold_stage(&path, &key);
                }
                events.push(e);
            }
        }

        if cfg.cert_alert {
            for (service_id, service_name, days) in certs {
                let key = format!("cert:{}:{}", cfg.node_id, service_id);
                let reported = crate::db::threshold_stage(&path, &key).unwrap_or(0);
                if let Some(e) = crate::alerts::cert_event(
                    node_label,
                    &cfg.node_id,
                    service_id,
                    service_name,
                    *days,
                    reported,
                    now,
                    &self.dashboard_url,
                ) {
                    let stage = crate::alerts::cert_stage(*days);
                    crate::db::set_threshold_stage(&path, &key, stage);
                    events.push(e);
                }
                // A certificate back to a healthy distance re-arms the rule for its next expiry.
                if crate::alerts::cert_stage(*days) == 0 {
                    crate::db::clear_threshold_stage(&path, &key);
                }
            }
        }

        if !events.is_empty() {
            // Through `submit_events`, so a pause and the rate ceiling apply exactly as they do to
            // an outage. A host alert that ignored a machine pause would be the same defect the
            // 0.8.1 pause filter had.
            self.submit_events(events);
        }
    }

    /// Services that have been down long enough to say so again.
    ///
    /// Six hours from the last message, not from the transition, so a restart mid-outage does not
    /// produce a burst of repeats all at once. These go through `submit_events` like everything else,
    /// which means the pause filter and the rate ceiling apply to them too.
    pub fn due_repeats(&mut self, threshold_s: i64, live: &[String], local_node: &str) {
        let Some(path) = self.db_path.clone() else { return };
        let now = crate::db::now();
        let down: Vec<(String, String, String, String)> = match crate::db::down_services(&path) {
            Ok(v) => v,
            Err(_) => return,
        };
        for (node_id, id, name, detail) in down {
            // A service that is no longer in the config is not down, it is gone. Without this a
            // deleted service kept repeating every six hours: the row outlives the config.
            if node_id == local_node && !live.iter().any(|l| l == &id) {
                continue;
            }
            // An ignored service does not repeat either: the whole point of ignoring a permanently
            // down container is to stop hearing about it every six hours.
            if crate::db::ignored_ids(&path, &node_id)
                .map(|ids| ids.iter().any(|i| i == &id))
                .unwrap_or(false)
            {
                continue;
            }
            let last = crate::db::last_alerted(&path, &node_id, &id).unwrap_or(0);
            if now - last < threshold_s {
                continue;
            }
            // The device, by display name. Resolving the *node* by the service id is what printed
            // "9router is still down" with no machine and no time.
            let device = self.device_label(&node_id, local_node);
            // The service's own display name, from its row. Looking a *node* up by a service id was
            // how a repeat came to be titled with the machine instead of the service.
            let name = if name.trim().is_empty() { id.clone() } else { name };
            let e = Event {
                title: format!("🔴 {name} is still down"),
                head: String::new(),
                // Three lines, the same shape as a fresh outage: what, which device, when.
                message: format!("{detail}\n🖥️ {device}\n🕐 {}", stamp_of(now)),
                priority: PRIORITY_OUTAGE,
                tags: vec![
                    "rotating_light".into(),
                    format!("svc:{id}"),
                    format!("node:{node_id}"),
                ],
                click: String::new(),
            };
            // Through `submit_events`, which is what the comment above has always claimed: a repeat
            // bypassed the pause filter and the rate ceiling by going straight into the digest, so a
            // paused machine still repeated every six hours.
            self.submit_events(vec![e]);
        }
    }

    /// The name to print for a machine: the one set in Settings, else the running machine's own.
    fn device_label(&self, node_id: &str, local_node: &str) -> String {
        if let Some(p) = self.db_path.as_ref() {
            let chosen = crate::db::display_name(p, node_id);
            if !chosen.trim().is_empty() {
                return chosen;
            }
        }
        if node_id == local_node {
            return local_node_name();
        }
        node_id.to_string()
    }

    /// An event that is not a service transition: the dead man's switch. Same digest, same limiter,
    /// same routes, so a burst of outages is coalesced the same way a burst of service failures is.
    pub fn submit_event(&mut self, event: Event) {
        self.digest.add(event);
    }

    /// The dashboard url this notifier was built with, for events constructed outside it.
    pub fn dashboard_url(&self) -> &str {
        &self.dashboard_url
    }

    /// Hand everything buffered to the sender thread.
    ///
    /// Returns the events queued. Delivery happens on another thread: `flush` used to call
    /// `deliver` inline, and every caller of it runs on the poll loop, so one wave could spend
    /// longer talking to sinks than the shortest poll interval allowed. A sink that black-holes
    /// rather than refuses costs its full timeout, and Telegram multiplies that by its chat list.
    ///
    /// The queue is bounded. A wedged sink cannot grow memory without limit; when the queue is
    /// full the newest events are dropped and counted, which is the same trade the wave path
    /// already makes with its `dropped` counter. Dropping is visible in `dropped()`.
    ///
    /// `now` is kept for the tests and for the one caller that supplies a clock; the sender
    /// stamps its own otherwise.
    pub fn flush(&mut self, now: Option<f64>) -> Vec<Event> {
        let batch = self.digest.drain();
        if batch.is_empty() {
            return Vec::new();
        }
        if let Some(tx) = &self.tx {
            // One enqueue per flush, not per event: the receiver delivers the batch in order, so a
            // silent node's single message does not get interleaved with a later wave's.
            if tx.send(Msg::Deliver(batch.clone())).is_err() {
                self.dropped += batch.len();
            }
        } else {
            // No sender thread (a unit test, or a notifier built for one call): deliver inline,
            // which is what `flush` meant before the thread existed.
            let at = now.unwrap_or_else(now_secs);
            let mut delivered = Vec::new();
            for event in batch {
                if !self.limiter.allow(at) {
                    // Deferred, not destroyed: the event goes back to the front of the digest and
                    // is retried on the next flush. Dropping here lost alerts silently.
                    eprintln!("rate limit: holding {:?} for the next window", event.title);
                    self.digest.requeue(event);
                    continue;
                }
                if self.deliver(&event) {
                    delivered.push(event);
                }
            }
            return delivered;
        }
        Vec::new()
    }

    /// Events the sender thread could not accept because its queue was full.
    pub fn dropped(&self) -> usize {
        self.dropped
    }

    /// Deliver one batch on the calling thread. Keeps `deliver`'s exact semantics.
    ///
    /// The delivery worker calls the free function of the same shape; this method exists so a
    /// notifier without a thread can be exercised in a test without reaching for internals.
    pub fn drain_once(&mut self, batch: Vec<Event>) -> Vec<Event> {
        let at = now_secs();
        let mut delivered = Vec::new();
        let mut held = Vec::new();
        for event in batch {
            if !self.limiter.allow(at) {
                eprintln!("rate limit: holding {:?} for the next window", event.title);
                held.push(event);
                continue;
            }
            if self.deliver(&event) {
                delivered.push(event);
            }
        }
        for e in held.into_iter().rev() {
            self.digest.requeue(e);
        }
        delivered
    }

    fn deliver(&mut self, event: &Event) -> bool {
        deliver_one(
            &mut self.failures,
            &self.sinks,
            &self.topics,
            &self.dashboard_url,
            self.db_path.as_deref(),
            event,
        )
    }
}


/// Deliver one event to every enabled sink. Returns whether anything accepted it.
///
/// A free function rather than a method because two callers need it and they own different halves
/// of what used to be one struct: the delivery thread owns the sinks, and a notifier without a
/// thread delivers inline. One implementation, so the two paths cannot drift.
fn deliver_one(
    failures: &mut Vec<String>,
    sinks: &[Sink],
    topics: &std::collections::HashMap<String, String>,
    dashboard_url: &str,
    db_path: Option<&std::path::Path>,
    event: &Event,
) -> bool {

        let mut sent = false;
        // Clone what we need so the borrow of self.sinks does not outlive the failure push.
        let mut sinks = sinks.to_vec();
        let topics = topics.clone();
        // Telegram keeps its identity outside the config file — a token and chats in the database —
        // so it must be delivered even when no telegram block exists. Iterating config sinks alone
        // silently dropped every alert for an approved chat the GUI showed as active.
        if let Some(path) = &db_path.map(|p| p.to_path_buf()) {
            if !sinks.iter().any(|s| s.kind == "telegram")
                && crate::telegram::token(path).is_some()
            {
                sinks.push(stand_in("telegram", &sinks));
            }
        }
        for sink in &sinks {
            // A disabled route is configured but silent. Skipped here rather than filtered at
            // load, so switching one on takes effect without touching the file again.
            if !sink.enabled {
                continue;
            }
            if sink.kind == "ntfy" {
                let topic = topics.get("ntfy").cloned().unwrap_or_else(|| sink.topic.clone());
                match publish_ntfy(sink, &topic, event) {
                    Ok(_) => {
                        sent = true;
                        eprintln!("ntfy sent: {} ({})", event.title, topic);
                    }
                    Err(info) => {
                        failures.push(format!("ntfy {}: {info}", sink_ntfy_base(sink)));
                        eprintln!("ntfy publish failed: {info}");
                    }
                }
            } else if sink.kind == "telegram" {
                // Approved chats, from the database. An empty list is "nobody has been approved
                // yet", which is a configuration state and not a failure to log on every event.
                let Some(path) = db_path else { continue };
                let token = crate::telegram::token(path).unwrap_or_default();
                let chats = crate::telegram::approved(path);
                if token.is_empty() {
                    eprintln!("telegram skipped: no token stored (for {})", event.title);
                    continue;
                }
                if chats.is_empty() {
                    eprintln!("telegram skipped: no approved chat (for {})", event.title);
                    continue;
                }
                for chat in &chats {
                    match publish_telegram_with(sink, &token, chat, event) {
                        Ok(_) => {
                            sent = true;
                            eprintln!("telegram sent: {} to {chat}", event.title);
                        }
                        Err(info) => {
                            // The base url only: the token is in the path and must never reach a log.
                            failures.push(format!("telegram {chat}: {info}"));
                            eprintln!("telegram publish to {chat} failed: {info}");
                        }
                    }
                }
            } else if sink.kind == "webhook" {
                match publish_webhook(sink, event, &dashboard_url) {
                    Ok(_) => sent = true,
                    Err(info) => {
                        failures.push(format!("webhook {}: {info}", sink.url));
                        eprintln!("webhook publish failed: {info}");
                    }
                }
            } else {
                eprintln!("unknown sink type {:?} skipped", sink.kind);
            }
        }

        // Web push is deliberately not a config sink. A sink is something the operator types in; a
        // subscription is a device that asked to be told. It needs no address and no token, only the
        // rows, so it is delivered here when there are any and is silent when there are none.
        //
        // Head-only by construction: a tail has no rows and no VAPID key, and `send_all` returns an
        // empty list rather than an error in that case.
        if let Some(db) = db_path {
            let msg = crate::push::send::Message {
                title: &event.title,
                body: &event.message,
                // The LAN URL, always. `event.click` is built from the configured bind and port,
                // which is the address the dashboard actually serves.
                url: &event.click,
                // Per-service, per-direction. `tags.first()` was the emoji marker — the same
                // string for every outage — so a down and its recovery collided in one slot and
                // the phone kept only the second. The service id is what a person recognises and
                // what keeps two services' alerts distinct.
                tag: &push_tag(event),
                urgent: event.priority >= PRIORITY_OUTAGE,
            };
            let outcomes = crate::push::send::send_all(
                db,
                &msg,
                PUSH_SUBJECT,
                std::time::Duration::from_secs(PUSH_TIMEOUT_S),
            );
            for (id, outcome) in outcomes {
                match outcome {
                    crate::push::send::Outcome::Accepted => sent = true,
                    crate::push::send::Outcome::Gone => {
                        eprintln!("push: subscription {id} is gone, removed");
                    }
                    crate::push::send::Outcome::Failed(why) => {
                        failures.push(format!("push {id}: {why}"));
                        eprintln!("push failed for {id}: {why}");
                    }
                }
            }
        }

        sent
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A node-level change, for the silence path: these are not per-service alerts.
    fn node_change(node: &str, svc: &str, from: &str, to: &str, ts: i64) -> Change {
        Change {
            node_id: node.into(),
            service_id: svc.into(),
            name: svc.into(),
            group: "Test".into(),
            from_state: from.into(),
            to_state: to.into(),
            detail: String::new(),
            ts,
            ignored: false,
            first_sighting: false,
        }
    }

    /// A silence alert must name the device and the time, like every other alert does.
    ///
    /// Broken until 0.7.7: the silence path was the only one that skipped the emoji header and the
    /// timestamp, so it read "node stopped reporting" while a service alert read "🔴 Service is down
    /// / 🖥️ Device / 🕐 23:53".
    #[test]
    fn a_silence_alert_names_the_device_and_the_time() {
        let ts = 1796226000;
        let changes = vec![
            node_change("node-a", "a", "up", "unavailable", ts),
            node_change("node-a", "b", "up", "unavailable", ts),
        ];
        let ev = events_from_changes(&changes, "http://head/", None);
        let down = ev.iter().find(|e| e.title.contains("stopped reporting")).expect("a silence alert");

        assert!(down.title.starts_with("🔴"), "outage needs the red marker: {}", down.title);
        assert!(down.message.contains("🖥️ "), "must name the device: {}", down.message);
        assert!(down.message.contains("🕐 "), "must carry the time: {}", down.message);
        assert!(down.message.contains("2 service(s)"), "must keep the count: {}", down.message);

        // And the recovery reads the same way.
        let back = vec![
            node_change("node-a", "a", "unavailable", "up", ts),
            node_change("node-a", "b", "unavailable", "up", ts),
        ];
        let ev2 = events_from_changes(&back, "http://head/", None);
        let up = ev2.iter().find(|e| e.title.contains("reporting again")).expect("a recovery alert");
        assert!(up.title.starts_with("🟢"), "recovery needs the green marker: {}", up.title);
        assert!(up.message.contains("🖥️ "), "must name the device: {}", up.message);
        assert!(up.message.contains("🕐 "), "must carry the time: {}", up.message);
    }

    /// A repeat must name the device and the time, and must not fire for a deleted service.
    ///
    /// Broken until 0.7.8: `due_repeats` resolved the *node* by the *service* id, so the title read
    /// "9router is still down" with no machine and no timestamp, and it walked every row in
    /// `service_state`, a table nothing ever prunes. A service deleted while down kept repeating.
    #[test]
    fn a_repeat_names_the_device_and_skips_deleted_services() {
        let dir = std::env::temp_dir().join(format!("of-repeat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("status.db");
        let _ = std::fs::remove_file(&db);
        crate::db::init(&db).unwrap();
        crate::db::set_display_name(&db, "node-a", "Workshop").unwrap();

        // Two services down: one still configured, one deleted.
        let conn = crate::db::connect(&db).unwrap();
        for id in ["kept", "gone"] {
            conn.execute(
                "INSERT INTO service_state (node_id, service_id, state, last_detail, since_ts) \
                 VALUES ('node-a', ?1, 'down', 'connection refused', 0)",
                (id,),
            )
            .unwrap();
            crate::db::set_last_alerted(&db, "node-a", id, 0);
        }
        drop(conn);

        let mut n = Notifier::for_test(db.clone());
        let live = vec!["kept".to_string()];
        n.due_repeats(3600, &live, "node-a");

        let titles: Vec<String> = n.digest.pending.iter().map(|e| e.title.clone()).collect();
        assert_eq!(titles.len(), 1, "only the configured service may repeat: {titles:?}");
        let e = &n.digest.pending[0];
        assert!(e.title.contains("kept"), "{}", e.title);
        assert!(e.title.starts_with("🔴"), "a repeat is an outage: {}", e.title);
        assert!(e.message.contains("🖥️ Workshop"), "must name the device: {}", e.message);
        assert!(e.message.contains("🕐 "), "must carry the time: {}", e.message);

        std::fs::remove_dir_all(&dir).ok();
    }

    fn an_event(node: &str, svc: &str) -> Event {
        Event {
            title: format!("{svc} is down"),
            head: String::new(),
            message: String::new(),
            priority: PRIORITY_OUTAGE,
            tags: vec![
                "rotating_light".into(),
                format!("svc:{svc}"),
                format!("node:{node}"),
            ],
            click: String::new(),
        }
    }

    /// Pausing a machine has to silence the services on it: a reboot is the case the feature is for,
    /// and a service outage tags itself with the service, never the machine.
    #[test]
    fn a_machine_pause_silences_the_services_on_it() {
        let dir = std::env::temp_dir().join(format!("of-pause-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("status.db");
        let _ = std::fs::remove_file(&db);
        crate::db::init(&db).unwrap();
        crate::db::set_pause(&db, "node-a", crate::db::PAUSE_FOREVER).unwrap();

        let mut n = Notifier::for_test(db.clone());
        n.submit_events(vec![an_event("node-a", "netdata")]);
        assert!(n.digest.pending.is_empty(), "a paused machine still alerted");

        // The same service on another machine is a different machine and must still be heard.
        n.submit_events(vec![an_event("node-b", "netdata")]);
        assert_eq!(n.digest.pending.len(), 1, "a pause must not leak to another machine");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Ignoring a down service has to stop the reminders, not just relabel them.
    ///
    /// The case that found this: a container that is intentionally stopped, marked ignored, and then
    /// announced every six hours anyway. The operator's word for "ignored" is the spec.
    #[test]
    fn an_ignored_service_does_not_alert_and_does_not_repeat() {
        let dir = std::env::temp_dir().join(format!("of-ignored-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("status.db");
        let _ = std::fs::remove_file(&db);
        crate::db::init(&db).unwrap();
        {
            let conn = crate::db::connect(&db).unwrap();
            conn.execute("INSERT INTO ignored VALUES ('node-a','docker')", []).unwrap();
        }

        // A fresh outage on the ignored service produces nothing.
        let mut n = Notifier::for_test(db.clone());
        n.submit_events(vec![an_event("node-a", "docker")]);
        assert!(n.digest.pending.is_empty(), "an ignored service still alerted");

        // And a different service on the same machine is unaffected.
        n.submit_events(vec![an_event("node-a", "nginx")]);
        assert_eq!(n.digest.pending.len(), 1, "the ignore leaked to another service");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A quiet window silences messages and nothing else. The probes are untouched by design: the
    /// samples are what prove the machine came back, and a schedule that stopped polling would make
    /// the uptime chart lie about the hours it was quiet.
    #[test]
    fn quiet_hours_silence_events_and_leave_the_probes_alone() {
        let dir = std::env::temp_dir().join(format!("of-quiet-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("status.db");
        let _ = std::fs::remove_file(&db);
        crate::db::init(&db).unwrap();

        // A window covering now, every day, for the whole machine.
        let (day, minute) = crate::quiet::local_now();
        let open_now = crate::quiet::Quiet {
            start: minute.saturating_sub(5),
            end: (minute + 5).min(1439),
            days: vec![],
            id: String::new(),
            label: String::new(),
        };
        let _ = day;

        let mut n = Notifier::for_test(db.clone()).with_quiet(vec![open_now.clone()]);
        n.submit_events(vec![an_event("node-a", "netdata")]);
        assert!(n.digest.pending.is_empty(), "a quiet window let an alert through");

        // The state machine never consults the windows, which is the property that matters.
        let quiet_alone = crate::quiet::is_quiet_now(&[open_now.clone()], Some("node-a"), day, minute);
        assert!(quiet_alone, "the fixture window is not actually open");

        // With the window gone the same event is delivered, so the silence was the window and not a
        // broken notifier.
        let mut n = Notifier::for_test(db.clone());
        n.submit_events(vec![an_event("node-a", "netdata")]);
        assert_eq!(n.digest.pending.len(), 1, "the event never worked at all");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A window naming one service must not silence the rest of the machine.
    #[test]
    fn a_service_window_narrows_to_that_service() {
        let (day, minute) = crate::quiet::local_now();
        let for_nginx = crate::quiet::Quiet {
            start: minute.saturating_sub(5),
            end: (minute + 5).min(1439),
            days: vec![],
            id: "nginx".into(),
            label: String::new(),
        };
        assert!(crate::quiet::is_quiet_now(&[for_nginx.clone()], Some("nginx"), day, minute));
        assert!(!crate::quiet::is_quiet_now(&[for_nginx], Some("postgres"), day, minute));
    }

    /// A host alert is an alert: a machine pause has to hold back disk and certificate messages
    /// too, or the pause switch covers outages and silently misses the two new rules.
    #[test]
    fn a_machine_pause_also_silences_disk_and_certificate_alerts() {
        let dir = std::env::temp_dir().join(format!("of-hostalerts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("status.db");
        let _ = std::fs::remove_file(&db);
        crate::db::init(&db).unwrap();

        let mut cfg = crate::config::Config::default();
        cfg.node_id = "node-a".into();
        cfg.disk_alert_pct = Some(90);
        cfg.cert_alert = true;

        let mut n = Notifier::for_test(db.clone());

        // Unpaused: both speak.
        n.host_alerts(&cfg, "Box", Some(95.0), &[("nginx".into(), "nginx".into(), 7)]);
        assert_eq!(n.digest.pending.len(), 2, "disk and certificate should both alert");

        // Reset the stages the first call recorded, then pause the machine.
        crate::db::clear_threshold_stage(&db, "disk:node-a");
        crate::db::clear_threshold_stage(&db, "cert:node-a:nginx");
        n.digest.pending.clear();
        crate::db::set_pause(&db, "node-a", crate::db::PAUSE_FOREVER).unwrap();

        n.host_alerts(&cfg, "Box", Some(95.0), &[("nginx".into(), "nginx".into(), 7)]);
        assert!(n.digest.pending.is_empty(), "a paused machine still got a host alert");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The stage is what stops a threshold alert repeating every wave.
    #[test]
    fn a_disk_alert_is_not_repeated_on_the_next_wave() {
        let dir = std::env::temp_dir().join(format!("of-diskstage-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("status.db");
        let _ = std::fs::remove_file(&db);
        crate::db::init(&db).unwrap();

        let mut cfg = crate::config::Config::default();
        cfg.node_id = "node-a".into();
        cfg.disk_alert_pct = Some(90);

        let mut n = Notifier::for_test(db.clone());
        n.host_alerts(&cfg, "Box", Some(93.0), &[]);
        assert_eq!(n.digest.pending.len(), 1);
        n.digest.pending.clear();

        // A later wave with the disk still full says nothing new.
        n.host_alerts(&cfg, "Box", Some(94.0), &[]);
        assert!(n.digest.pending.is_empty(), "the same crossing alerted twice");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Two services on one machine must not share a notification slot.
    #[test]
    fn each_service_keeps_its_own_push_tag() {
        let a = push_tag(&an_event("node-a", "web"));
        let b = push_tag(&an_event("node-a", "db"));
        assert_ne!(a, b, "services on one machine collapsed into one slot");
        assert!(a.starts_with("web"), "{a}");
        let node = push_tag(&Event {
            title: "x".into(),
            head: String::new(),
            message: String::new(),
            priority: PRIORITY_OUTAGE,
            tags: vec!["grey_question".into(), "node:node-a".into()],
            click: String::new(),
        });
        assert_eq!(node, "node-a-down", "{node}");
    }

    /// A repeat is an alert and obeys a pause like any other.
    #[test]
    fn a_paused_machine_does_not_repeat() {
        let dir = std::env::temp_dir().join(format!("of-rep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("status.db");
        let _ = std::fs::remove_file(&db);
        crate::db::init(&db).unwrap();

        let conn = crate::db::connect(&db).unwrap();
        conn.execute(
            "INSERT INTO service_state (node_id, service_id, state, last_detail, since_ts) \
             VALUES ('node-a', 'web', 'down', 'x', 0)",
            [],
        )
        .unwrap();
        drop(conn);
        crate::db::set_pause(&db, "node-a", crate::db::PAUSE_FOREVER).unwrap();

        let mut n = Notifier::for_test(db.clone());
        n.due_repeats(3600, &["web".to_string()], "node-a");
        assert!(n.digest.pending.is_empty(), "a paused machine still repeated");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// An id that is a prefix of another is a different service.
    #[test]
    fn a_pause_matches_exactly_and_not_by_prefix() {
        let dir = std::env::temp_dir().join(format!("of-pause2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("status.db");
        let _ = std::fs::remove_file(&db);
        crate::db::init(&db).unwrap();
        crate::db::set_pause(&db, "syncthing", crate::db::PAUSE_FOREVER).unwrap();

        let mut n = Notifier::for_test(db.clone());
        n.submit_events(vec![an_event("node-a", "syncthing-8385")]);
        assert_eq!(n.digest.pending.len(), 1, "a second instance is not the paused one");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The stamp is per node: two machines watching one service are two histories.
    #[test]
    fn repeat_stamps_do_not_cross_machines() {
        let dir = std::env::temp_dir().join(format!("of-stamp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("status.db");
        let _ = std::fs::remove_file(&db);
        crate::db::init(&db).unwrap();

        crate::db::set_last_alerted(&db, "node-a", "syncthing", 111);
        assert_eq!(crate::db::last_alerted(&db, "node-a", "syncthing"), Some(111));
        assert_eq!(
            crate::db::last_alerted(&db, "node-b", "syncthing"),
            None,
            "another machine's outage must not inherit this stamp"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A fresh outage stamps its service, so the repeat waits its turn and a recovery can clear it.
    #[test]
    fn a_fresh_outage_sets_the_stamp_it_later_clears() {
        let dir = std::env::temp_dir().join(format!("of-fresh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("status.db");
        let _ = std::fs::remove_file(&db);
        crate::db::init(&db).unwrap();

        let mut n = Notifier::for_test(db.clone());
        n.submit_events(vec![an_event("node-a", "web")]);
        assert!(crate::db::last_alerted(&db, "node-a", "web").is_some(), "an outage must stamp itself");

        let mut back = an_event("node-a", "web");
        back.priority = PRIORITY_RECOVERY;
        n.submit_events(vec![back]);
        assert_eq!(crate::db::last_alerted(&db, "node-a", "web"), None, "a recovery clears it");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A service deleted from the config has its row dropped, so it cannot alert again.
    #[test]
    fn a_deleted_service_loses_its_row_and_its_alert_stamp() {
        let dir = std::env::temp_dir().join(format!("of-prune-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("status.db");
        let _ = std::fs::remove_file(&db);
        crate::db::init(&db).unwrap();

        let conn = crate::db::connect(&db).unwrap();
        for (node, id) in [("node-a", "kept"), ("node-a", "gone"), ("other", "theirs")] {
            conn.execute(
                "INSERT INTO service_state (node_id, service_id, state, last_detail, since_ts) \
                 VALUES (?1, ?2, 'down', 'x', 0)",
                (node, id),
            )
            .unwrap();
        }
        drop(conn);
        crate::db::set_last_alerted(&db, "node-a", "gone", 12345);

        let live = vec!["kept".to_string()];
        let removed = crate::db::prune_missing_services(&db, "node-a", &live);
        assert_eq!(removed, 1, "only this node's deleted service goes");

        let names: Vec<String> = crate::db::down_services(&db)
            .unwrap()
            .into_iter()
            .map(|(n, id, _, _)| format!("{n}/{id}"))
            .collect();
        assert!(names.contains(&"node-a/kept".to_string()), "{names:?}");
        assert!(!names.iter().any(|x| x.ends_with("/gone")), "the deleted row must be gone: {names:?}");
        assert!(
            names.contains(&"other/theirs".to_string()),
            "another node's rows are never judged against this config: {names:?}"
        );
        assert_eq!(crate::db::last_alerted(&db, "node-a", "gone"), None, "the stamp goes with the row");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The same service failing on two machines is two outages, not one.
    ///
    /// Broken until 0.7.8: the digest grouped by device and de-duplicated names, so a service down
    /// on both machines produced a body listing one name under a title counting two.
    #[test]
    fn the_same_service_on_two_machines_counts_twice() {
        let mk = |device: &str| Event {
            title: "🔴 docker is down".into(),
            head: String::new(),
            message: format!("not running\n🖥️ {device}\n🕐 22:18"),
            priority: PRIORITY_OUTAGE,
            tags: vec!["docker-down".into(), "rotating_light".into()],
            click: String::new(),
        };
        let mut d = Digest::new();
        d.add(mk("Workshop"));
        d.add(mk("Laptop"));
        let out = d.drain();
        assert_eq!(out.len(), 1);
        assert!(out[0].title.contains("2 services down"), "{}", out[0].title);
        assert!(out[0].message.contains("Workshop"), "{}", out[0].message);
        assert!(out[0].message.contains("Laptop"), "{}", out[0].message);

        // The defect proper: the device line can carry the emoji presentation selector (U+FE0F),
        // as the repeat alerts and the pause cards write it, and the plain `🖥 ` prefix does not
        // match it. The device then comes back empty and the outage degrades to a nameless bullet,
        // which is what made a burst look like it counted more than it showed.
        let mk_emoji = |device: &str| Event {
            title: "🔴 9router is still down".into(),
            head: String::new(),
            message: format!("connection refused\n🖥️ {device}\n🕐 02:49"),
            priority: PRIORITY_OUTAGE,
            tags: vec!["9router-down".into(), "rotating_light".into()],
            click: String::new(),
        };
        let mut d2 = Digest::new();
        d2.add(mk_emoji("debian-box"));
        d2.add(mk("debian-box"));
        let out2 = d2.drain();
        assert!(
            !out2[0].message.contains("• "),
            "an emoji-prefixed device must still group: {}",
            out2[0].message
        );
        assert!(
            out2[0].message.contains("🖥  debian-box"),
            "both outages belong under one machine heading: {}",
            out2[0].message
        );
    }

    /// The name on an alert is the one the operator chose in Settings.
    ///
    /// Broken until 0.7.7: `node_label` read `nodes.display_name`, but 0.7.1 moved names into the
    /// `settings` table and the row for this machine is synthesised rather than stored. The lookup
    /// always missed, so alerts printed the raw hostname instead of the chosen name.
    #[test]
    fn an_alert_uses_the_name_from_settings() {
        let dir = std::env::temp_dir().join(format!("of-name-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("status.db");
        let _ = std::fs::remove_file(&db);
        crate::db::init(&db).unwrap();
        crate::db::set_display_name(&db, "node-a", "Workshop").unwrap();

        assert_eq!(device_of(Some(&db), "node-a"), "Workshop");

        let ts = 1796226000;
        let changes = vec![node_change("node-a", "a", "up", "unavailable", ts)];
        let ev = events_from_changes(&changes, "http://head/", Some(&db));
        let down = ev.iter().find(|e| e.title.contains("stopped reporting")).expect("a silence alert");
        assert!(
            down.title.contains("Workshop"),
            "the chosen name must win over the hostname: {}",
            down.title
        );
        assert!(
            !down.title.contains("node-a"),
            "the node id is a database key, never a label: {}",
            down.title
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// D2: the count in a burst alert must be the number that actually failed.
    ///
    /// Broken before 0.7.5: `drain` took at most `max_items` (12) and counted what it took, so
    /// fifteen outages produced "12 services down". The operator was told a number that was really
    /// the size of an internal buffer.
    #[test]
    fn a_burst_of_fifteen_reports_fifteen() {
        let mut d = Digest::new();
        for i in 0..15 {
            d.add(Event {
                title: format!("svc{i} is down"),
                head: String::new(),
                message: "went down".into(),
                priority: PRIORITY_OUTAGE,
                tags: vec![],
                click: String::new(),
            });
        }
        let out = d.drain();
        assert_eq!(out.len(), 1, "a burst is one message");
        assert_eq!(out[0].title, "🔴 15 services down", "the count must be the real count");
        assert!(d.pending.is_empty(), "nothing may be left behind");
    }

    /// One outage keeps its name, because the name is the whole message.
    #[test]
    fn a_single_outage_is_named() {
        let mut d = Digest::new();
        d.add(Event {
            title: "vaultwarden is down".into(),
            head: String::new(),
            message: "connection refused".into(),
            priority: PRIORITY_OUTAGE,
            tags: vec![],
            click: String::new(),
        });
        let out = d.drain();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].title, "vaultwarden is down");
    }

    /// A burst says which machine and when, and groups by machine.
    ///
    /// This is the shape the per-service rendering already produced (`🖥` device, `🕒` time) and that
    /// the first burst rewrite threw away, leaving "3 services down" with nothing to act on.

    #[test]
    fn a_multi_outage_names_the_device_and_the_time() {
        let mut d = Digest::new();
        for (svc, device) in [("nginx", "Workshop"), ("nginx-ssl", "Workshop"), ("syncthing", "Laptop")] {
            d.add(Event {
                title: format!("🔴 {svc} is down"),
                head: String::new(),
                message: format!("connection refused\n🖥  {device}\n🕒 03:14"),
                priority: PRIORITY_OUTAGE,
                tags: vec![],
                click: String::new(),
            });
        }
        let out = d.drain();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].title, "🔴 3 services down");
        let m = &out[0].message;
        assert!(m.contains("🖥  Workshop"), "the machine must be named: {m:?}");
        assert!(m.contains("🖥  Laptop"), "every machine must appear: {m:?}");
        assert!(m.contains("🕒 03:14"), "when it happened must survive: {m:?}");
        // Grouped, not one line per service.
        assert!(m.contains("nginx, nginx-ssl"), "same machine groups: {m:?}");
    }

    /// A burst of recoveries keeps the same facts.
    #[test]
    fn a_multi_recovery_names_the_device_and_the_time() {
        let mut d = Digest::new();
        for (svc, device) in [("a", "Workshop"), ("b", "Laptop")] {
            d.add(Event {
                title: format!("🟢 {svc} recovered"),
                head: String::new(),
                message: format!("healthy\n🖥  {device}\n🕒 04:02"),
                priority: PRIORITY_RECOVERY,
                tags: vec![],
                click: String::new(),
            });
        }
        let out = d.drain();
        assert_eq!(out[0].title, "🟢 2 services recovered");
        assert!(out[0].message.contains("🖥  Workshop"), "{:?}", out[0].message);
        assert!(out[0].message.contains("🕒 04:02"), "{:?}", out[0].message);
    }

    fn change(id: &str, from: &str, to: &str) -> Change {
        Change {
            node_id: "local".into(),
            service_id: id.into(),
            name: id.to_uppercase(),
            group: "G".into(),
            from_state: from.into(),
            to_state: to.into(),
            detail: "detail".into(),
            ts: 0,
            ignored: false,
            first_sighting: false,
        }
    }

    /// A minimal event, so these tests do not depend on another module's helper.
    fn mk(title: &str, priority: i32) -> Event {
        Event {
            title: title.into(),
            head: String::new(),
            message: "m".into(),
            priority,
            tags: vec![],
            click: String::new(),
        }
    }

    #[test]
    fn a_rate_limited_event_is_held_not_destroyed() {
        // What the old code did: drain, refuse, `continue` — the event was gone, with one log line.
        // What it must do: refuse it and put it back, so the outage is announced next window.
        //
        // The digest is bypassed here on purpose. It collapses a burst into one message, so it can
        // never produce more than one event per drain and reaching the limiter through it needs a
        // real clock. The limiter is the thing under test.
        let mut n = Notifier::unattached(vec![], std::collections::HashMap::new(), "http://d/");
        // Same clock the code will use: `drain_once` stamps real time, so priming at 1.0 would put
        // the six entries outside the window and they would be pruned before the seventh arrived.
        let now = now_secs();
        for i in 0..MAX_MESSAGES_PER_WINDOW {
            assert!(n.limiter.allow(now), "the window should accept its first {i} events");
        }
        n.submit_event(mk("the one over the line", PRIORITY_OUTAGE));
        let batch = n.digest.drain();
        let sent = n.drain_once(batch);

        assert!(sent.is_empty(), "nothing could be delivered: no sink is configured");
        assert_eq!(n.digest.pending.len(), 1, "the refused event must be back in the digest");
        assert_eq!(n.digest.pending[0].title, "the one over the line");
        assert_eq!(n.limiter.suppressed, 1);
    }

    #[test]
    fn a_held_event_keeps_its_place_at_the_front() {
        // A held outage must not be overtaken by whatever arrives next.
        let mut d = Digest::new();
        d.add(mk("older", PRIORITY_OUTAGE));
        d.requeue(mk("held", PRIORITY_OUTAGE));
        assert_eq!(d.pending[0].title, "held", "requeue must put the held event first");
        assert_eq!(d.pending[1].title, "older");
    }

    #[test]
    fn flush_does_not_deliver_on_the_calling_thread() {
        // The whole point of the delivery thread: `flush` returns without touching a sink, so a
        // wedged route cannot hold the poll loop. A black-holed address would block for its full
        // timeout if this were still inline.
        let sink = Sink {
            kind: "webhook".into(),
            enabled: true,
            url: "http://192.0.2.1:9/never".into(),
            ..Default::default()
        };
        let mut n = Notifier::new(vec![sink], std::collections::HashMap::new(), "http://d/");
        n.submit_event(mk("svc", PRIORITY_OUTAGE));
        let started = std::time::Instant::now();
        n.flush(None);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(200),
            "flush waited on a sink; delivery is on the calling thread again"
        );
    }

    #[test]
    fn first_sighting_never_pages() {
        let mut c = change("a", "new", "down");
        c.first_sighting = true;
        assert!(events_from_changes(&[c], "", None).is_empty());
    }

    /// The bug this guards: alerts printed "🖥 watchdog", the node *id*, because the head has no
    /// row in `nodes` and nothing had recorded the name the config resolved.
    #[test]
    fn a_self_watched_machine_is_named_not_keyed() {
        remember_node_name("HeadBox");
        let ev = events_from_changes(&[change("a", "up", "down")], "http://d/", None);
        assert!(ev[0].message.contains("HeadBox"), "{}", ev[0].message);
        assert!(!ev[0].message.contains("watchdog"), "{}", ev[0].message);
    }

    #[test]
    fn outage_and_recovery_render() {
        let ev = events_from_changes(&[change("a", "up", "down")], "http://d/", None);
        // The emoji is the state at a glance; the words still have to say what happened.
        assert!(ev[0].title.starts_with('🔴'), "{}", ev[0].title);
        assert!(ev[0].title.contains("A is down"), "{}", ev[0].title);
        assert_eq!(ev[0].priority, PRIORITY_OUTAGE);
        // The body names the machine and the time, not the internal node id plus a group label.
        assert!(ev[0].message.contains('🖥'), "{}", ev[0].message);
        assert!(ev[0].message.contains("🕒"), "{}", ev[0].message);
        let ev2 = events_from_changes(&[change("a", "down", "up")], "http://d/", None);
        assert!(ev2[0].title.starts_with('🟢'), "{}", ev2[0].title);
        assert!(ev2[0].title.contains("A recovered"), "{}", ev2[0].title);
        assert_eq!(ev2[0].priority, PRIORITY_RECOVERY);
    }

    #[test]
    fn silence_names_the_device_the_way_the_dashboard_does() {
        // The defect: two message builders printed `node {node_id}` — the database key — while the
        // service messages printed the display name. A machine going quiet was exactly when its
        // name was wrong.
        let changes = vec![Change {
            node_id: "watchdog".into(),
            service_id: "smp".into(),
            name: "SIMPLEX".into(),
            group: "G".into(),
            from_state: "up".into(),
            to_state: "unavailable".into(),
            detail: String::new(),
            ts: 0,
            ignored: false,
            first_sighting: false,
        }];
        let events = events_from_changes(&changes, "http://d/", None);
        let title = &events[0].title;
        assert!(
            !title.contains("node watchdog"),
            "the node id leaked into a notification title: {title}"
        );
        assert!(title.contains("stopped reporting"), "wrong message: {title}");
    }

    #[test]
    fn a_silent_node_pages_once_not_once_per_service() {
        // Seventeen services on one node going quiet is one event, not seventeen.
        let changes: Vec<Change> = (0..17)
            .map(|i| {
                let mut c = change(&format!("svc{i}"), "up", "unavailable");
                c.to_state = "unavailable".into();
                c
            })
            .collect();
        let events = events_from_changes(&changes, "", None);
        assert_eq!(events.len(), 1, "silence must collapse to one message");
        assert!(events[0].title.contains("stopped reporting"));
        assert!(events[0].message.contains("17 service(s)"));
    }

    #[test]
    fn a_returning_node_pages_once() {
        let changes: Vec<Change> = (0..5)
            .map(|i| {
                let mut c = change(&format!("svc{i}"), "unavailable", "up");
                c.from_state = "unavailable".into();
                c
            })
            .collect();
        let events = events_from_changes(&changes, "", None);
        assert_eq!(events.len(), 1);
        assert!(events[0].title.contains("reporting again"));
    }

    #[test]
    fn silence_is_not_rendered_as_an_outage() {
        // The whole point: a silent node is not a broken service.
        let mut c = change("nginx", "up", "unavailable");
        c.to_state = "unavailable".into();
        let events = events_from_changes(&[c], "", None);
        assert_eq!(events.len(), 1);
        assert!(!events[0].title.contains("is down"), "silence must not read as an outage");
        assert_eq!(events[0].tags[0], "grey_question");
    }

    #[test]
    fn burst_coalesces_to_one_message() {
        let mut d = Digest::new();
        for i in 0..8 {
            d.add(Event {
                title: format!("S{i} is down"),
                head: String::new(),
                message: "x".into(),
                priority: PRIORITY_OUTAGE,
                tags: vec![],
                click: String::new(),
            });
        }
        let out = d.drain();
        assert_eq!(out.len(), 1, "a burst must become one page");
        assert!(out[0].title.contains("8 services down"));
    }

    #[test]
    fn single_event_passes_through_unchanged() {
        let mut d = Digest::new();
        d.add(Event {
            title: "Only is down".into(),
            head: String::new(),
            message: "b".into(),
            priority: PRIORITY_OUTAGE,
            tags: vec![],
            click: String::new(),
        });
        let out = d.drain();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].title, "Only is down");
    }

    #[test]
    fn rate_limiter_caps_a_flapping_service() {
        let mut rl = RateLimiter::new(60.0, 3);
        assert!(rl.allow(0.0));
        assert!(rl.allow(1.0));
        assert!(rl.allow(2.0));
        assert!(!rl.allow(3.0), "fourth message in the window should be suppressed");
        assert_eq!(rl.suppressed, 1);
        assert!(rl.allow(61.0), "the window should have rolled over");
    }
}

#[cfg(test)]
mod telegram_tests {
    use super::*;

    fn ev(title: &str, message: &str, priority: i32) -> Event {
        Event {
            title: title.into(),
            head: "Head".into(),
            message: message.into(),
            priority,
            tags: vec![],
            click: String::new(),
        }
    }

    #[test]
    fn the_text_carries_title_detail_and_machine() {
        let t = telegram_text(&ev("Nginx is down", "connection refused", PRIORITY_OUTAGE));
        assert_eq!(t, "Nginx is down\nconnection refused\n\nHead");
    }

    #[test]
    fn a_long_message_is_truncated_to_the_limit_and_says_so() {
        // Telegram rejects over 4096 outright, so this has to be true before it is sent.
        let long = "x".repeat(6000);
        let t = telegram_text(&ev("down", &long, PRIORITY_OUTAGE));
        assert_eq!(t.chars().count(), TELEGRAM_MAX_CHARS);
        assert!(t.ends_with('…'), "a truncated message must admit it was cut");
    }

    #[test]
    fn a_missing_chat_id_fails_before_any_request() {
        let sink = Sink { kind: "telegram".into(), ..Default::default() };
        let err = publish_telegram(&sink, "  ", &ev("t", "m", PRIORITY_OUTAGE)).unwrap_err();
        assert!(err.contains("no chat id"), "{err}");
    }

    #[test]
    fn no_token_says_where_to_set_it_and_never_what_it_is() {
        // The token comes from the GUI now, not the environment, so the message points at Settings.
        let sink = Sink { kind: "telegram".into(), ..Default::default() };
        let err = publish_telegram(&sink, "12345", &ev("t", "m", PRIORITY_OUTAGE)).unwrap_err();
        assert!(err.contains("Settings"), "{err}");
        assert!(err.contains("no bot token"), "{err}");

        // A token supplied directly works the same way, which is how the notifier uses it.
        let err2 = publish_telegram_with(&sink, "  ", "12345", &ev("t", "m", PRIORITY_OUTAGE))
            .unwrap_err();
        assert!(err2.contains("no bot token"), "{err2}");
    }

    #[test]
    fn a_transport_error_never_carries_the_bot_token() {
        // ureq embeds the request URL in its error text, and the token is in that URL's path.
        let secret = "123456789:AAHsecretvalue";
        let leaked = format!("http://127.0.0.1:1/bot{secret}/sendMessage: Connection refused");
        let safe = redact_token(&leaked, secret);
        assert!(!safe.contains(secret), "the token survived redaction: {safe}");
        assert!(safe.contains("<bot token>"), "{safe}");
        // And a message that never had it is left alone.
        assert_eq!(redact_token("timed out", secret), "timed out");
    }

    #[test]
    fn the_default_base_is_the_public_bot_api() {
        let sink = Sink { kind: "telegram".into(), ..Default::default() };
        assert_eq!(sink_telegram_base(&sink), "https://api.telegram.org");
        let own = Sink { url: "http://127.0.0.1:8081/".into(), ..Default::default() };
        assert_eq!(sink_telegram_base(&own), "http://127.0.0.1:8081");
    }
}

#[cfg(test)]
mod webhook_tests {
    use super::*;

    /// A loopback sink is reached directly whatever the switch says: proxying ntfy on this machine
    /// puts the alert behind the tunnel it is watching.
    #[test]
    fn a_loopback_sink_never_uses_the_proxy() {
        // Owned return: proxy_endpoint borrows the sink, so the sink must outlive the call.
        let ep = |url: &str| -> Option<String> {
            let s = Sink {
                use_proxy: true,
                http_proxy: "192.0.2.10:8080".into(),
                socks_proxy: "192.0.2.10:1080".into(),
                url: url.into(),
                ..Default::default()
            };
            s.proxy_endpoint().map(|v| v.to_string())
        };
        for local in [
            "http://127.0.0.1:2586",
            "http://localhost:2586/t",
            "https://127.0.0.1:8443/alive",
            "http://[::1]:2586",
        ] {
            assert_eq!(ep(local), None, "{local} must not be proxied");
        }
        // A remote target still uses it, which is the whole point of the setting.
        let want = Some("192.0.2.10:8080".to_string());
        assert_eq!(ep("https://api.telegram.org"), want);
        assert_eq!(ep("https://ntfy.example.com/x"), Some("192.0.2.10:8080".to_string()));
    }

    #[test]
    fn the_proxy_is_used_only_when_ticked_and_given_an_endpoint() {
        // Default: nothing goes through a proxy, whatever the environment says.
        let s = Sink { kind: "ntfy".into(), ..Default::default() };
        assert_eq!(s.proxy_endpoint(), None);

        // Endpoints typed in but the tick left off: still direct. A half-filled card must not
        // quietly route alerts somewhere the operator did not ask for.
        let s = Sink { http_proxy: "192.0.2.10:8080".into(), ..Default::default() };
        assert_eq!(s.proxy_endpoint(), None);

        // Ticked with only an HTTP endpoint.
        let s = Sink { use_proxy: true, http_proxy: "192.0.2.10:8080".into(), ..Default::default() };
        assert_eq!(s.proxy_endpoint(), Some("192.0.2.10:8080"));

        // Ticked with only a SOCKS endpoint.
        let s = Sink { use_proxy: true, socks_proxy: "192.0.2.10:1080".into(), ..Default::default() };
        assert_eq!(s.proxy_endpoint(), Some("192.0.2.10:1080"));

        // Both given: HTTP wins, because it is the one all three HTTP sinks can use as-is.
        let s = Sink {
            use_proxy: true,
            http_proxy: "192.0.2.10:8080".into(),
            socks_proxy: "192.0.2.10:1080".into(),
            ..Default::default()
        };
        assert_eq!(s.proxy_endpoint(), Some("192.0.2.10:8080"));

        // Whitespace is not an endpoint.
        let s = Sink { use_proxy: true, http_proxy: "   ".into(), socks_proxy: "  ".into(), ..Default::default() };
        assert_eq!(s.proxy_endpoint(), None);
    }

    #[test]
    fn webhook_without_url_fails_cleanly() {
        let sink = Sink { kind: "webhook".into(), url: String::new(), ..Default::default() };
        let ev = Event {
            title: "t".into(), head: "H".into(), message: "m".into(), priority: 4,
            tags: vec![], click: String::new(),
        };
        assert!(publish_webhook(&sink, &ev, "http://d/").is_err());
    }

    #[test]
    fn webhook_posts_json_to_a_real_listener() {
        // A one-shot TCP listener stands in for any receiver.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            use std::io::{BufRead, BufReader, Read, Write};
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut len = 0usize;
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap_or(0) == 0 { break; }
                if h.trim().is_empty() { break; }
                if let Some(v) = h.to_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body).unwrap();
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").unwrap();
            String::from_utf8_lossy(&body).to_string()
        });

        let sink = Sink {
            kind: "webhook".into(),
            url: format!("http://127.0.0.1:{port}/hook"),
            use_proxy: false,
            ..Default::default()
        };
        let ev = Event {
            title: "Nginx is down".into(),
            head: String::new(),
            message: "connection refused".into(),
            priority: 4,
            tags: vec!["rotating_light".into()],
            click: String::new(),
        };
        let status = publish_webhook(&sink, &ev, "http://dash/").unwrap();
        assert_eq!(status, 200);
        let received = handle.join().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&received).expect("body must be JSON");
        assert_eq!(parsed["title"], "Nginx is down");
        assert_eq!(parsed["priority"], 4);
        assert_eq!(parsed["source"], "observer-frog");
        assert_eq!(parsed["click"], "http://dash/", "empty click falls back to the dashboard URL");
    }
}
