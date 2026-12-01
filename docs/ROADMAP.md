# Roadmap

This is the shape of the project from where it stands to 0.7.5. Each version below is a theme, not
a task list. The detailed plan for a version gets written when that version starts, from this
document.

Everything here is scoped by one rule: the thing must earn its place. A feature that adds a
dependency, a moving part, or an attack surface needs a reason stronger than "it would be nice".

---

## Shipped

| Version | What landed |
|---|---|
| 0.1 | One binary, one config, five probe kinds, catalog, PWA dashboard |
| 0.2 | Two machines: head aggregates, tail reports over HTTP, dual listener (TLS for phones, plain for tails) |
| 0.3 | Install and autostart on macOS and Linux, Settings GUI, service RAM on cards, silence and 413 gates |
| 0.4 | Role switching as a live setting, pairing with operator approval, one stable unit name, service discovery and add-from-panel |
| 0.5 | Operator sign-in, listener identity, TLS upload from Settings, scheme discovery for pairing |
| 0.6 | Notification routes in Settings (ntfy and webhook), a dead man's switch, bounded poll interval |
| 0.6.1 | Ubuntu 26.04 support, discovery merged with explicit services on every path, retention act
| 0.6.2 | Telegram, through a BotFather bot |
| 0.6.3 | SimpleX — **withdrawn**, built and then removed |
| 0.6.4 | Thirty days of uptime, drawn from `hourly_rollup` |
| 0.6.5 | SimpleX deleted entirely; routes reduced to ntfy, webhook and Telegram; a new service appears without a reload |
| 0.6.6 | `install` writes a default config on a clean machine; the example config stopped probing software nobody has; the bind address became a three-way choice |

**0.6.6 is the current release.** 179 tests, one source tree, macOS and two Linux distributions, and
two published binaries — a Mach-O and a statically linked musl ELF.

---

## Where the code actually is

Measured, not remembered, because this document had drifted a version and forty tests behind.

| | |
|---|---|
| Rust | 13,709 lines across 24 modules |
| Frontend | `index.html`, 5,574 lines, one file, no build step |
| Service worker | `sw.js`, 58 lines, three listeners |
| Tests | 179 |
| Schema | v11 |
| API routes | 32 dashboard routes, 2 shared with the reports port |
| Release artefact | 3.0 MB Mach-O / 4.1 MB static ELF |

Three things in `docs/CODE-MAP.md` are no longer true, and one is worth stating here because it is the
kind of error that wastes an afternoon: **`/api/notify/test` is in `DASHBOARD_ROUTES`** (the list has
32 entries and a test asserts that count), and the schema is **v11**, not v10. The map's line counts
drifted the same way.

The gap the map describes is real but narrower than it claims: the enumeration test compares
`DASHBOARD_ROUTES` against a hardcoded `32` and against `REPORTS_PORT_ROUTES` — it never scans the
match arms in `route()`. So a route added to the router without being added to the list still passes.
The test protects a constant, not reality. Fixing it is one function and belongs in whichever version
touches the router next.

---

## 0.5.0: close the door (shipped)

**Why it was first:** the admin API had been unauthenticated and reachable on the plain-HTTP report
port. Anyone on the LAN could add services, flip the role, approve pairing requests or unpair
machines.

### What landed

- **Operator sign-in.** One password, bcrypt cost 12. Session cookie is `HttpOnly`, `SameSite=Lax`,
  `Secure` when the listener has TLS. Logins are serialised, because bcrypt on a two-core box would
  otherwise starve the poller, and rate-limited per peer: five failures, fifteen minutes.
- **Listener identity.** A dashboard route asked of the report port answers 404, as if it did not
  exist there. The two listeners finally know which one they are.
- **Every admin route gated, reads included.** Service and machine names are the thing an attacker
  wants.
- **Machines keep their own scheme.** A tail presents a bearer token and cannot hold a session. Token
  for machines, cookie for people.
- **Nothing worth reading in the shell.** The dashboard is not in the page source while signed out,
  and the header and progress strip hide with it: they name the machine and its port.
- **TLS upload from Settings.** Two file pickers, not path fields. The pair is parsed, proven to
  match, and only then written: random temp names, `0600` key, `0644` certificate, atomic rename. A
  refused upload writes nothing at all.
- **Pairing finds the dashboard by itself.** The port comes from discovery, the scheme is discovered
  by asking the listener. Neither is assumed, so a head with a certificate and one without are both
  reachable from the same button.
- **No way to remove the password.** Decided against while testing: a dashboard that anyone holding
  an unlocked phone can open to the whole LAN is not a setting worth having.

### Not in scope, and still not

Per-user accounts. Roles. 2FA. Password recovery. One operator, one password.

### Verified on real machines

Every operator route returns 401 without a session. A dashboard route on the report port returns 404
while tail reports still work. The phone loads the dashboard over HTTPS with an uploaded certificate.
Backgrounding the app and reopening shows a blank screen. With the LAN unplugged it opens to a
neutral message. `passwd --reset` from the console changes the password and ends every session. Two
machines, one acting as head, pairing approved by hand.

The plan, kept for the reasoning rather than as a task list: [PLAN-0.5.0.md](PLAN-0.5.0.md).

---

## 0.6.0: notifications that reach you (shipped)

**Why it was next:** the dashboard answers when you look at it. This is the version where it tells you
without being asked.

### What landed

- **Notification routes in Settings.** ntfy and webhook, one shape: a tick, an address, an optional
  token variable, a proxy opt-in, and a test button that publishes through the real route code. Head
  only; a tail's tab says why it is greyed.
- **A disabled route is quiet, not absent.** Unticking keeps every field and stops sending. Clearing
  deletes the block, and asks first.
- **`enabled` is always written explicitly**, so a route the operator switched off can never be read
  back as a pre-0.6.0 block and silently resurrected by the default.
- **A dead man's switch.** A tail notices its head has stopped answering and says so once. The
  heartbeat is the report it already sends. Three states, one message per transition, a fixed five
  minute threshold, and a monotonic clock so a sleeping laptop does not alarm on waking.
- **Bounded poll interval**, 15 to 60 seconds, refused rather than clamped. This is what lets the
  threshold be a constant.
- **The head hands its alert routes to tails** on every report answer, errors included, because the
  cases that most need a message are the ones where the head is not serving.

### Not in scope, and still not

Web push (VAPID, subscriptions, a service worker handler). Telegram. Per-service or
per-severity routing. Digest and quiet hours. A watchdog for a single-machine install.

The plan, kept for the reasoning rather than as a task list: [PLAN-0.6.0.md](PLAN-0.6.0.md).

---

## 0.6.1: a third machine (shipped)

**Why it was next:** the software ran on two machines I controlled and had never met one I did not.
A headless Ubuntu server is the honest test of that.

### What landed

- **Ubuntu 26.04 support.** Same static binary, built on Debian and copied outward, because a binary
  built on the newer glibc would not run on the older one. Fifteen services monitored on a machine
  with no display server and no toolchain.
- **Discovery merged with explicit services, on every path that reads a config.** This was the
  release's real work. Discovery had been gated on `services.is_empty()`, which meant a config
  naming even one service switched it off; and the three places that read a config — boot, the
  one-shot reporter, and the config watcher — each had their own copy of the logic, so they
  disagreed. On the Ubuntu box that read as twelve services present at boot and absent one wave
  later, with the head marking each one "no longer reporting". One function now, called from all
  three.
- **Retention that runs.** `db::prune` and its 24-hour and 30-day constants had existed since the
  schema was written and were called only by a test. The table had reached 93k rows and 56 hours of
  history against a documented 24. It now prunes hourly on whichever node owns the database, and the
  first tick reclaimed 39,866 rows.
- **Notifications proven end to end.** The sink pointed at a port nothing listened on, so no alert
  had ever been delivered. Fixed, then verified by stopping a real service and watching the down and
  recovery messages arrive on a phone.
- **The catalog carries what it actually knows.** Sunshine's entry now says that a headless Linux
  box binds its web UI while being unable to capture a desktop, so `up` is not proof of a working
  stream host. WireGuard's says it is two implementations, not one program on two platforms.

### What it did not do

Windows still has no machine, so it has no proof. `9router` and `osiris` were left off the Ubuntu box
by decision — one is a 820 MB Next.js app on a 3.5 GB Atom, the other publishes no release assets.
The `docker` entry still names the macOS process, so it reads down on a Linux host that runs Docker.

The plan: [PLAN-0.6.1.md](PLAN-0.6.1.md).

---

## The route to 0.7.0

The detailed plan now lives in [PLAN-0.6.2-0.6.5.md](PLAN-0.6.2-0.6.5.md). The version map:

| Version | Theme | State |
|---|---|---|
| 0.6.2 | Telegram, through a BotFather bot | **shipped** |
| 0.6.3 | SimpleX | **withdrawn — built, then removed.** The route worked end to end for sending but the bot's contact-approval flow never surfaced a request reliably, and the maintenance cost of supervising a third-party chat client outweighed the benefit. Code and docs deleted; the address published by any earlier bot is dead. |
| 0.6.4 | Thirty days of uptime, drawn from `hourly_rollup` | **shipped** |
| 0.6.5 | Cleanup | **shipped — SimpleX removed entirely, the notification routes reduced to ntfy, webhook and Telegram, and a newly added service now appears without a page reload** |
| 0.6.6 | Install path | **shipped — `install` writes a default config instead of refusing on a clean machine, the example config no longer probes software you may not have, and the dashboard bind address is a three-way choice in Settings** |
| 0.7.0 | PWA install and web push on **iOS and Android** | not started |
| 0.7.5 | Windows, gated on a machine actually existing | not started |

That document opens with fourteen rules that every channel must satisfy — the contract ntfy already
meets. The point of the next two versions is that they arrive without teaching the codebase a second
way to notify.

**0.7.0 now has a detailed plan: [PLAN-0.7.0.md](PLAN-0.7.0.md)** — eight work packages, and the
three decisions that were open above are settled there: `ece` (features off) plus `p256` rather than
the async `web-push` crate; the VAPID key as a 0600 file beside the database, following the
precedent `tls-key.pem` already set; and push sitting *beside* ntfy because a head that is down sends
no push.

A fourth machine is not scheduled: three tails share one head today and nothing in the code counts
machines.

---

## 0.7.0: installable on a phone, and push that arrives

**Windows moved to 0.7.5** so this version can be one thing: making the dashboard a real app on the
two phone platforms the operator actually carries, with notifications that arrive when the app is
closed.

### What already exists, so the scope is honest

| Piece | State today |
|---|---|
| `manifest.json` | present: name, `display: standalone`, icons 192/512 plus maskable |
| `sw.js` | present: network-first shell cache, network-only `/api/*`, versioned cache |
| Install prompt | none — the operator installs from the browser menu by hand |
| Push | **nothing**: no VAPID, no subscription table, no `push` listener |
| TLS | already served by the head (`tls_cert`/`tls_key` in config), which is what makes push possible at all |

So 0.7.0 is **push plus the install affordance**, not a PWA from scratch.

### Scope

- **VAPID key pair**, generated by the head, stored beside the database, exposed once for backup.
  Editable from Settings; a restore must keep existing subscriptions valid.
- **A `push_subscriptions` table** keyed by endpoint digest, with node, user agent and creation time.
  One row per device, not per session: a subscription is a device's standing permission.
- **Subscribe/unsubscribe endpoints**, operator-gated like every other write, plus a `push` and
  `notificationclick` handler in the service worker.
- **An installed-app path**. The manifest is already correct; what is missing is telling the
  operator *how* to install it — Android shows an in-app prompt the page can trigger, iOS requires
  Share → Add to Home Screen with no API. Two different instructions, so the UI must know which.
- **A test button that proves delivery**, not just submission: enqueue, wait for the push service
  to accept it, and report the real failure when there is one.

### The platform difference that shapes the code

These are not cosmetic differences and they change what "done" means:

- **iOS**: push works **only** when the site is installed to the Home Screen, **only** over HTTPS
  with a trusted certificate, and the permission prompt may only be raised from a user gesture.
  An uninstalled iOS Safari tab cannot receive push at all. So on iOS the UI must first detect
  "not installed" and explain the Add-to-Home-Screen step instead of offering a button that cannot
  work.
- **Android**: Chrome delivers push to an ordinary tab, but the notification is only *reliable*
  once installed — an uninstalled site loses its subscription more readily and cannot show a badge.
  Android also honours `beforeinstallprompt`, which iOS never fires, so the install affordance is
  API-driven on one platform and instructions-only on the other.
- **Both**: subscriptions expire and rotate. A `410 Gone` or `404` from the push service means the
  row is dead and must be deleted, never retried.

### Done when

- A subscription on a real iPhone (installed to the Home Screen) and a real Android device each
  receive an alert **with the app closed**.
- On iOS, an uninstalled visit explains installation rather than offering a dead button.
- A revoked subscription is deleted on the first `410`/`404`, not retried.
- The VAPID private key can be backed up and restored, and a restored key keeps existing
  subscriptions working — proven by restoring into a second database and delivering.
- An action button in the notification opens the dashboard at the affected service.

### Open decisions this version must settle

1. **Web-push crate or in-tree VAPID + payload encryption.** The encryption (RFC 8291, aes128gcm)
   is nontrivial to hand-roll and easy to get subtly wrong; the `web-push` crate is small. Lean
   toward the crate and record why.
2. **Where the VAPID key lives.** Beside the database is the obvious answer; the question is whether
   it is a file, a `settings` row, or both with the file winning. It must be restorable.
3. **Whether push replaces ntfy or sits beside it.** Push cannot serve a head that is down — a push
   needs the head to send it. So push is **not** a head-death channel, and ntfy/Telegram stay.

Telegram and the graphs shipped in 0.6.2 through 0.6.4; see the plan linked above. Ubuntu's
reboot test, the last open item from 0.6.1, is proven: the observer started 29 seconds after boot
with no login sessions.

---

## Continuous, not version-gated

- **Catalog expansion.** Every entry is data. Adding one is a config block plus a signature that
  proves identity, never code.
- **Probe accuracy.** When a probe is wrong, the entry is wrong, not the platform.
- **The 10-minute rule.** Never work silently; every long operation reports progress or stops.

---

## Deliberately not doing

These have been decided against, and are recorded so they are not re-argued:

- **Prometheus export.** No demand, and a second metrics surface to keep correct.
- **Multi-head or failover.** One head, always. Two heads are two dashboards, not a cluster.
- **Container packaging.** A container cannot see host processes or the host's memory; the entire
  point is measuring the real machine.
- **Store-and-forward.** A tail that cannot reach its head loses those samples. A buffer is a second
  database with its own failure modes.
- **A certificate authority.** The product terminates TLS; it does not issue or renew.
- **Free-form probe builder.** The catalog exists so that a card means a known thing.
- **Arch Linux.** Rolling release means the runtime moves underneath a static binary that was tested
  against a snapshot, and the failure mode is subtle rather than loud. Two stable distributions cover
  the Linux case; a third that changes weekly buys breadth at the cost of a support promise nobody
  can keep.

---

## Open decisions

Recorded here so a later version answers them deliberately:

1. **Platform breadth.** Windows is scheduled as **0.7.5** on its own, because it needs more than a
   trivial service definition (Task Scheduler is not systemd) and it is gated on a machine actually
   existing to test against. It does not delay 0.7.0.
2. **Graph granularity.** Per-service first, or per-node first.
3. ~~**Push client.**~~ **Settled in 0.7.0.** The `web-push` crate is async and pins `hyper` 0.14;
   this program has no runtime and would be adopting one for a single feature. `ece` with
   `default-features = false` plus `p256` keeps the static musl build honest.
4. ~~**The VAPID key pair.**~~ **Settled in 0.7.0.** A file beside the database, mode 0600, generated
   on first push use, restorable, never rotated automatically because rotation kills every existing
   subscription.

Settled during review: no pairing verification code, because the head's approval already proves what
a code would; the login view replaces the shell rather than covering it, so an authenticated view
never exists in the DOM before a session does; and the first-run password is the default `123456`
rather than a setup token, because a token file is a second place to look and a default that must be
changed is one place to remember. A password cannot be removed: only replaced.
