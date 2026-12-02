# 0.7.5: things you can watch that are not in the catalog

**Why this version:** the catalog decides what this program can see. Twenty-three entries is a short
list, and every service not on it is invisible to the dashboard. No amount of curating that list fixes
it, because the set of things people run is unbounded. So this version adds a way in for the two cases
the catalog cannot cover: a service with a port that nobody has written an entry for, and a job that
has no port at all.

Four smaller things ride along, and three of them are defects rather than features.

## Done when

An operator adds a service that is not in the catalog, by name and port, and watches it go up and down.
An operator adds a cron job or script, copies a URL into their crontab, and gets one alert when the job
stops running. A certificate that expires in twelve days says so on the card. A pause button silences a
machine for an hour and it resumes by itself. A service that stays down keeps reminding you. And the
401 bug is gone: a service answering 401 when the config asked for 200 no longer reads up.

---

## The defects first, because they are already live

### D1. `expect_status` is silently overridden

`probe_http` has two branches that disagree. In the 2xx/3xx branch an explicit `expect_status` is
honoured; in the 4xx/5xx branch `ALIVE_CODES` wins regardless:

```rust
if ALIVE_CODES.contains(&code) { return result(STATE_UP, …) }   // 401 is UP even if you asked for 200
```

So the one case a signature is meant to catch, a service that is up but not the one you think, reads
green. Fixed as part of the status-list work below.

### D2. A burst alert reports the wrong number

`Digest::drain` takes at most `max_items` (12) and renders `"{n} services down"` from what it took. With
fifteen services down, the operator is told twelve. The count has to be the true count.

### D3. `expected_off` is a promise nothing keeps

The field parses, survives the API round trip, and no code reads it. The catalog comment says it
excludes a service from uptime; nothing does. The behaviour it described is what `ignored` already
provides, so the field is removed and the comment corrected. Deleting a dead field is the honest fix;
wiring a second mechanism that duplicates one already on the card would be worse.

---

## W1. Two new kinds of addable thing

Both live at the **top of the add dropdown**, in their own neon treatment, above the catalog entries.
They are tools rather than services, so they are never discovered and the scan is untouched.

The picker currently renders `catalogEntries` in one flat loop. It gains a fixed header block rendered
before that loop: two rows, both with `svc-opt-custom` styling (an accent border and accent text, not a
new colour system), and both opening a form rather than writing a block immediately.

### Custom HTTP service

Four fields, and one of them has a default that matters:

| Field | Default | Note |
|---|---|---|
| Name | empty | anything; may duplicate a catalog name |
| Port | empty | 1-65535, validated before writing |
| Path | `/` | so `http://host:port/health` is expressible |
| Must contain | empty | **optional** |

**The signature is optional here, and required in the catalog.** That asymmetry is the whole design.
`catalog::parse` refuses an http entry without `verify_contains` because a shipped entry claiming a
default port must prove identity, or any listener on that port becomes "Sonarr". A custom entry has no
default port, and the operator typed this one after looking at their own machine, so the burden of it
being the right service is theirs.

Leaving the field empty is allowed and is **visible**: the card carries `no signature` beside the port,
so a check that only proves "something answered" says so rather than passing as verified. The form's
helper text says it once: a word from the page that proves it is yours, and that blank means the check
only proves a listener exists.

Written as an ordinary `[[service]]` block, so nothing about the config format changes:

```toml
[[service]]
id = "my-blog"
name = "My Blog"
group = "Custom"
probe = "http"
target = "http://192.0.2.20:8081/status"
contains = "my blog"
ports = "8081"
```

`id` is slugged from the name and auto-suffixed on collision exactly as catalog instances already are
(`sonarr-8990`), so two services called "My Blog" both exist.

### Custom push monitor

For a cron job, a systemd timer, a script, or anything on a machine where nothing can be installed.
Three fields:

| Field | Default | Note |
|---|---|---|
| Name | empty | anything |
| Expect a beat every | 15 minutes | 1 minute to 7 days |
| Grace | 25% of the interval | how late a beat may be before down |

On save it writes the service and shows the URL **once**, with a Copy button:

```
curl -fsS -X POST -H "Authorization: Bearer <secret>" \
  http://head:8771/api/beat/my-nightly-backup
```

The secret is generated per service, stored as a SHA-256 digest in `settings`, and displayed exactly
once, the same discipline the pairing flow already uses, for the same reason. Losing it means
regenerating, which for a crontab line is a one-line edit.

**The URL points at the report port, not the dashboard.** A script has no session and must not need
one. `/api/beat/<id>` is added to `REPORTS_PORT_ROUTES`, which today is exactly
`["/api/report", "/api/health"]` and is pinned by a count test that must be updated with it.

The probe reads no socket and makes no connection. It compares the stored beat timestamp against
`interval + grace` and returns `up` or `down`. That is the shape of `watchdog.rs`, which is the
existing proof that a missing beat is a state, not an error.

State lives in `service_state.last_detail` (a beat epoch) and `since_ts`, so no new table is needed.
When a push service is removed, its digest row goes with it.

---

## W2. Certificate expiry, checked daily

A probe cannot see a certificate without a TLS handshake, and `ureq` 2 does not expose the peer
certificate. `ureq` 3 added `tls_info()`, but migrating every call site is a version of its own work
and not worth a card detail.

So: a **separate** handshake, in the expiry check only, using `rustls` and the same connector the
server already builds for inbound TLS. Roughly forty lines, one connection per https service per day,
`ureq` untouched.

- **Cost:** one extra TLS connection per https service, once per 24 hours. Negligible.
- **Cooloff:** the expiry is remembered per service and re-checked 24 hours later. A certificate's
  expiry does not move between polls.
- **Immediate re-check** when a TLS pair is uploaded, because the operator just changed the thing the
  cache describes and a stale date for a day would look like a bug.
- **Where it shows:** in the card's `detail`, appended to the existing text:
  `HTTP 200 · cert expires in 12 days`. Under 21 days it becomes `degraded`, so the card turns amber
  before it turns red. Under 7 days the wording is `cert expires in 3 days`.
- **Failure to read is not a failure of the service.** If the handshake fails, the detail says
  `cert unreadable` and the state stays whatever the HTTP probe said. Expiry cannot make a working
  service look down.

---

## W3. Pause windows

One button per machine and per service, with a dropdown: 15 minutes, 30 minutes, 1 hour, 3, 6, 12, 24
hours, plus Resume.

Stored as an absolute epoch (`paused_until`), never a countdown. A countdown restarts on every
restart, and a pause that never ends is an alerts-off switch nobody remembers flipping.

- **The probe keeps running.** Pausing silences messages; it does not stop measuring, because the
  samples are what prove the machine came back.
- **Alerts are suppressed, state is recorded.** A service that goes down during a pause is `down` on
  the card, in amber rather than red.
- **One message when the window closes, if the service is still down.** Otherwise a planned reboot
  hides a real outage behind the plan.
- **The card stays visible** and says how much is left: `paused · 47 min remaining`. A card that
  disappears reads as broken monitoring.
- **Counters:** pauses are excluded from uptime the same way `ignored` is, so a planned window cannot
  drag a service's percentage down.

Both a machine-level pause and a service-level one, because restarting a box is the common case and
ticking ten services to do it is the reason people switch alerting off.

---

## W4. Re-alerting while down

A service down at midnight and still down at nine delivered one message. It now repeats.

- **Interval: 6 hours**, from the last message sent rather than from the transition, so a restart in
  the middle does not fire six messages at once.
- **It survives a restart.** The last-sent time is stored, not held in memory.
- **It goes through the same rate limiter** as everything else, so a re-alert cannot be the thing that
  trips the ceiling.
- **One message per re-alert cycle, not per service.** A burst re-alert is the same rendering as a
  burst alert: the count, not the names.

### The digest rewrite (D2)

```rust
if items.len() == 1 { return items; }                       // the name is the information
let n = items.len();                                        // the true count, not max_items
vec![Event { title: format!("{n} services down"), message: String::new(), … }]
```

One service down is named, because the name is the whole message. Two or more says only how many,
because the list is unreadable on a phone and the dashboard is one tap away. `max_items` stops
affecting correctness, but it still drops events from the count, so it is raised to a ceiling no
realistic machine reaches and the constant is renamed to say what it now means.

---

## W5. Status codes as a list

```toml
expect_status = [200, 301, 302]
expect_status = ["200-299"]
expect_status = 0            # unchanged meaning: any code that answers
```

- Parsed to `Vec<u16>`, ranges expanded at load, empty means "any".
- **`ALIVE_CODES` stops overriding an explicit expectation.** That is D1: if `expect_status` is set,
  it decides, and 401 in `ALIVE_CODES` only applies when no expectation was given.
- The detail string names what was wanted: `HTTP 401 (wanted 200-299)`.

### Catalog entries stay loose; a custom check without a signature does not

Two different jobs are being done here and conflating them would break working installs.

A **catalog entry** proves identity by signature. All thirteen http entries carry a `verify_path` and a
`verify_contains`, and `parse()` refuses one that does not. So the status code is not what identifies
the service: the fragment in the body is. Tightening the code would add nothing and would break the
two entries that answer 401 unauthenticated, v2raya among them.

A **custom entry** may have no signature at all. Then the code is the only evidence there is, and the
safe default is `200-299`, because "some listener answered" is not a monitor.

| | Signature | Status code |
|---|---|---|
| Catalog entry | required, verified | loose (any answering code), unchanged |
| Custom with signature | given by the operator | loose, like a catalog entry |
| Custom without signature | none, and the card says so | **`200-299`**, the one safety net left |

No catalog entry changes behaviour, and no user's config changes behaviour on upgrade. The stricter
default applies only where this version creates something new.

---

## W6. Card changes

Every custom card shows its port. Catalog cards already do; the custom ones need it because two
services may share a name.
A custom http service whose signature field was left blank carries `no signature` beside its port.
`unavailable` says how long: `last heard from 14 min ago` dates itself and needs no legend.
The silence alert counts what is missing: `workshop stopped reporting · 14 services unknown`.
"Unknown" is the honest word and it pre-empts the question.
Settings carries one line: a machine that stops reporting shows its services as unavailable, not
down, because silence is not the same as failure.

---

## Order of work

Each is its own commit, and the first three are checkable before any feature exists.

1. **D1**: `expect_status` honoured in both branches. One test per branch.
2. **D2**: digest counts what it has. One test with fifteen events.
3. **D3**: `expected_off` deleted, comment corrected, its round-trip test removed.
4. **W5**: status lists, parser and probe. Default becomes `200-299`.
5. **W1a**: custom http service: form, slug, write, card port, `no signature`.
6. **W1b**: custom push monitor: secret, `/api/beat`, report-port allowlist, probe kind.
7. **W4**: re-alert timer and the burst rendering it depends on.
8. **W3**: pause windows, both scopes.
9. **W2**: certificate expiry, daily, with the upload trigger.
10. **W6**: card wording.

## Tests that must exist

- A 401 with `expect_status = 200` reads **degraded**, and with no expectation reads **up**. This is
  D1 and it must be pinned in both directions.
- Fifteen simultaneous outages produce one message whose text contains `15`.
- One outage produces a message containing the service name.
- A custom http service with an empty `contains` is accepted by the config parser, while a **catalog**
  entry with an empty `verify_contains` is still refused. The asymmetry is the feature.
- `/api/beat` answers 401 with no secret, 200 with the right one, 401 with another service's secret, and
  404 for an unknown id.
- A beat older than `interval + grace` reads `down`; a fresh one reads `up`.
- `["200-299"]` parses to the same set as `[200, 201, … 299]` for a representative sample, and a code
  outside the range reads degraded.
- A paused service records state changes but sends nothing, and sends exactly one message when the
  window closes while it is still down.
- A re-alert does not fire twice within six hours across a process restart.

## Deliberately not in this version

- **Discovery of custom entries.** They have no default port; the operator supplies one. The scan finds
  official entries only, unchanged.
- **`ureq` 3.** The expiry check uses its own handshake rather than paying for a migration.
- **Per-service notification routing.** Every route still receives every event.
- **Windows.** 0.8.0, gated on a machine existing to test against.
- **A signature for push monitors.** There is nothing to verify: the beat itself is the proof.

## Open questions settled while writing this

The dropdown placement, the neon treatment, the discovery boundary, the per-service secret, the
absolute pause deadline, and the 6-hour re-alert interval were all decided before this document was
written. What remains genuinely open is the certificate handshake: whether `rustls` in the current
dependency set can read `notAfter` without a new crate, which is the first thing to check when W2
starts, and if it cannot, W2 is where the extra dependency is argued for.
