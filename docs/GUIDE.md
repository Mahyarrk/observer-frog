# observer-frog: the details

Everything here was in the README and got too long for it. If you only want to run the thing, the
README is enough.

## Two machines

Two is the common case, not the limit. Any number of tails can report to one head, and each keeps its
own dashboard on its own machine — so the ports below never collide, because they are different
machines. Three copies on three hosts each listening on 8770 are three separate sockets, not a
conflict.

Every copy always does both jobs: it probes this machine and keeps a dashboard, whether or not
anyone else is looking at it. Two settings decide what leaves the machine.

| Setting | Default | What it does |
|---------|---------|--------------|
| `[serve] enabled` | `true` | Aggregates other machines and watches for their silence |
| `report_to` | empty | Where this machine sends its own results |

A machine with `enabled = true` and nothing in `report_to` is a head: it collects. A machine with
`enabled = false` and a `report_to` is a tail: it sends. A machine with neither is idle. It still
shows its own numbers, and says in Settings that no head is paired. Nothing crashes, nothing
restarts.

Both switches are read while the process is running, so changing one takes effect within a few
seconds.

### One port for phones, one for tails

A phone installing the PWA needs TLS; a tail on a LAN should not be asked to manage certificates.
Both listeners can run at once over the same state:

```toml
[serve]
port = 8770           # TLS here, for browsers
report_port = 8771    # plain HTTP here, for tail reports
```

## Pairing

A tail should not be handed a password and told to trust whoever answers. Discovery finds heads on
the LAN; pairing is what turns one into a relationship.

```
tail:  finds a head, generates a token, asks to join
head:  shows the request in Settings with a tick and a cross
you:   click one
```

Until you click, that request is not a credential: the machine cannot report, and its node does not
appear in the roster. Approving stores the token's digest, so the token itself never travels from head
to tail and a stolen database does not hand anyone a working credential. Rejecting leaves the
machine unable to report.

Settings lists machines already paired, and removing one revokes its token for good: it has to ask
again.

## What survives, and what does not

The head stamps arrival time, so a tail with a wrong clock cannot corrupt the record. Reports are
idempotent: a retry over a flaky link changes nothing. A tail that stops reporting has its services
marked unavailable, never down, and you get one notification per node rather than one per service.

When a machine stops acting as head, it forgets every other machine completely: roster, history and
enrolment. That is a real unpairing, not a pause: the machines must ask again afterwards. Keeping
credentials for hosts it no longer watches would be worse.

Each device names itself from its own hostname. A display name can be set from the dashboard, and
clearing it restores the name the machine reports.

## Adding a service

There is a catalog of 22 common self-hosted things, each with a default port and a signature that
proves you are looking at it. The list is small on purpose: an entry is data, and a wrong entry
costs more than a missing one.

The catalog lives behind a gear icon in the header, in three tabs: This Node, Services, and Pairing.

```bash
FROG=./target/release/observer-frog
$FROG catalog             # everything available
$FROG catalog monitoring  # just one group
$FROG add syncthing       # prints a config block
$FROG add 9router --port 20127   # you moved it off the default
$FROG add sonarr --instance 2    # a second copy
```

Paste the block into `config.toml`. A running server picks the change up without a restart, and the
same actions are in the dashboard's Settings page.

The config lives at `~/Library/Application Support/observer-frog/config.toml` on macOS,
`~/.config/observer-frog/config.toml` on Linux, and `%APPDATA%\observer-frog\config.toml` on
Windows.

```toml
[node]
id = "local"
name = "My Server"

[serve]
bind = "127.0.0.1"
port = 8770

[[service]]
id = "9router"
name = "9router"
group = "Model Routing"
probe = "http"
target = "http://127.0.0.1:20128/"
ports = "20128"
contains = "/dashboard"
```

## Five kinds of probe

Every catalog entry compiles down to one of these, and you can write any of them by hand.

| probe | asks | example target |
|-------|------|----------------|
| `http` | does it answer, and does it look like itself | `http://127.0.0.1:8384/rest/noauth/health` |
| `tcp` | is the port accepting connections | `127.0.0.1:5432` |
| `process` | is a matching command line running | `dockerd` |
| `file_age` | was this file written recently | `~/backups/.last-run` |
| `file_json` | does a field in this JSON hold this value | `~/.state.json` plus `proxy.node` |

`process` is for things with no port: a sync client, a VM, a job that never opens a socket. It is
best-effort, because a hung process still reads as present. When that distinction matters, put an
`http` probe on the same service as well.

`file_age` is the honest probe for anything periodic. "Did it run in the last fifteen minutes" is a
better question than "is a process alive right now", which flaps every time a job finishes and exits.

`http` entries can carry a `contains` signature, checked against the body or the final URL. Without
it, whatever happens to be listening on the default port gets reported as your service.

## Running it without thinking about it

`install` writes the service definition and starts it. No plist, no unit file, no root:

```bash
observer-frog install     # LaunchAgent on macOS, user unit on Linux
observer-frog uninstall   # and it is gone
```

The same command is how an upgrade lands. It copies the binary somewhere durable, points the service
at that copy, and restarts it. So `install` after a rebuild is the whole upgrade procedure. A unit
that pointed at `target/release/` would break the first time anyone ran `cargo clean`.

Autostart can also be switched from Settings, which matters on a machine you reach from a phone.
Turning it off stops it starting at boot without stopping what is running now: those are different
questions, and the switch only answers the first.

On Linux the user unit needs lingering to start before anyone logs in:

```bash
loginctl enable-linger $USER
```

The installer says so rather than pretending the unit is enough on its own.

### Ubuntu

Tested on Ubuntu 26.04 LTS, headless, x86-64. Nothing here needs root except the package installs.

Build where the older glibc is. A binary built on Ubuntu 26.04 (glibc 2.43) will not start on
Debian 13 (2.41), while one built on Debian runs on both. Build on the older machine, copy outward.

```bash
# on the build machine
cargo build --release
scp rust/target/release/observer-frog server:~/.local/state/observer-frog/observer-frog

# on the server, as your normal user
observer-frog install          # user unit under ~/.config/systemd/user
loginctl enable-linger $USER   # so it starts at boot without a login
```

A fresh box needs no service list. With `discover = true` the first start asks the machine what it
is running, verifies each catalog entry by its signature, and merges the result with whatever the
config names by hand. Onboarding is then: install the software, restart the observer, confirm the
card.

**Config keys go above the first table header.** TOML joins every bare key after a `[table]` line to
that table, so this puts `discover` and `report_to` inside `[node]` where nothing reads them:

```toml
[node]
id = "server"

report_to = "..."      # wrong: this is node.report_to
discover = true        # wrong: this is node.discover
```

Put them first and the resolved config will say `role = head + tail` rather than `head`. When a tail
reports nothing, `observer-frog config` is the first thing to read.

**Ports.** Some software will not use the port the catalog expects, and the honest fix is to choose a
different port for that service rather than to edit the catalog. Two that bit on a real box:

- **v2rayA** listens on `2017` for its web UI and only takes `20170`/`20171` once a proxy node is
  connected. On a machine already running Xray on those ports, install v2rayA and never connect a
  node there — the UI alone is enough to be discovered and monitored.
- **Anything on 443.** A file or chat relay that defaults to `443` will collide with a web server;
  give it its own port in its own config rather than editing the catalog here.

**Old Python is sometimes required.** SearXNG does not build against Python 3.14, which Ubuntu 26.04
ships. `uv venv --python 3.12` gives it what it wants without touching the system interpreter.

## Things it deliberately does not do

No Docker. A container cannot see host processes, its own cgroup is not the host's memory, and
published ports are not the real listeners. Run it natively; mine sits around 8 MB resident.

No certificate authority. The binary terminates TLS when you give it `--tls-cert` and `--tls-key`,
but it will not issue or renew anything, so the certificate is yours to obtain. Those flags only work
from a shell: the installed service does not read them yet, so a service-managed head speaks plain
HTTP on its dashboard port. Config-file TLS is the next thing to land. Bind loopback by default and
put Caddy, nginx, WireGuard or Tailscale in front if you would rather not manage certificates.

No service control. There is no start or stop endpoint, so a bad token cannot restart anything.

No public status pages and no notification zoo. Three routes: ntfy, a Telegram bot, and a generic
webhook that takes a JSON POST. ntfy is preferred because it can be self-hosted, which means it still
works when the internet does not.

No store-and-forward. A tail that cannot reach the head loses those samples rather than queueing
them; there is no buffer to drain later.

No second service definition per role. One unit per machine, named for the machine rather than the
job, because a name that changes with a checkbox is a name a restart cannot find.

## Notifications

Configure them in Settings, on the Notifications tab. That tab exists only on the head, because the
head already sees every machine's services: a tail notifying too would duplicate every message.

Three routes, one shape. Each has an enable tick and a proxy opt-in; ntfy and the webhook also take a
URL and an optional token, Telegram takes a bot token and an approved chat. ntfy adds a topic.

**Binding.** Settings → This Node → Network offers three choices, and they are the whole of the
`bind` key: `127.0.0.1` for this machine only, `0.0.0.0` for every interface, or one specific
address — useful when a box has both a LAN and a tunnel address and you want the dashboard on only
one. The address is validated before it is written: a typo would otherwise take the listener down on
the next restart with no way back but a shell.

**Send a test message** publishes through the real route code, so a test that succeeds means
production will. It only appears on a route that is switched on.

**The proxy is one setting for the whole node.** Settings → Proxy collects an HTTP endpoint and a SOCKS
endpoint, and both are required once the box is ticked. Alerts reach their servers through the HTTP
one. Off is the default on purpose: an alert routed through the tunnel it is watching goes quiet
during exactly the outage you wanted to hear about.

What it proves, and what it cannot: a success means the ntfy server took the message. It does not
mean a device received it, because nothing in the protocol reports subscribers. If nothing appears on
your phone, the topic on this page does not match the one your app is subscribed to. That is the
first thing to check, and it is the most common mistake.

Unticking a route keeps everything you typed and simply stops sending. **Clear** deletes the block,
and asks twice.

### The config it writes

```toml
[[sink]]
type = "ntfy"
enabled = true
url = "http://ntfy.example.net:2586"  # your own ntfy, or leave empty for https://ntfy.sh
topic = "observer-frog"
token_env = ""                      # name of an env var holding a bearer token, if you need one
use_proxy = false                   # set true to send this route through a proxy you name below
http_proxy = ""                     # x.x.x.x:yyyy — for networks that block this service
socks_proxy = ""                    # x.x.x.x:yyyy — for routes that speak SOCKS only
```

```toml
[[sink]]
type = "webhook"
enabled = true
url = "https://hooks.example.net/frog"
token_env = ""
use_proxy = false
http_proxy = ""
socks_proxy = ""
```

A webhook receives this JSON:

```json
{
  "title": "Observer Frog head is down",
  "head": "HeadName",
  "message": "...",
  "priority": 4,
  "tags": ["rotating_light"],
  "click": "https://head.example.net:8770/",
  "source": "observer-frog"
}
```

`enabled` is written every time, including when it is false. A missing key would read back as enabled,
which is how a route you switched off would come back to life on the next save.

### The dead man's switch

A tail can tell when its head stops answering, and that is the one failure a head cannot report about
itself. It uses the report it already sends as the heartbeat, so nothing new is polled.

- A **200** means the head is up. Nothing is sent.
- **Any other answer** means the head is alive but refusing: usually a pairing or role problem. One
  `degraded` message is sent, and nothing more until things change.
- **No answer for five minutes** means the head is down. One `down` message is sent.
- When a 200 returns, one `up` message is sent.

Each transition sends one message. A head that stays down for an hour produces one alert, not twelve.

The five-minute threshold is fixed, and the poll interval is bounded between 15 and 60 seconds, so the
worst case is five missed pings.

**What it cannot do:** it needs another machine to notice, and an ntfy server that is not on the dying
head. If your head is the only machine and ntfy runs on the same box, nothing will tell you the
process died. That is stated on the tab rather than left to be discovered.

## Installing it on a phone, and push

The dashboard is a web app: a manifest, a service worker, and every icon a Home Screen asks for. It
can be installed on both phones, and once installed it can receive notifications **while closed**.

### Installing

| | Android (Chrome) | iOS (Safari) |
|---|---|---|
| How | the browser offers "Install app", or menu → Add to Home screen | Share → **Add to Home Screen** |
| Then | open it from the launcher | open it from the Home Screen |
| Reaches | the same dashboard, offline shell included | the same dashboard |

On iOS there is no in-app install button, because iOS fires no event to hang one on. That is the
platform, not a gap here.

### Why install matters more on iOS

**An iOS Safari tab cannot receive a notification at all.** Only an app on the Home Screen can. So the
Push card shows the install steps instead of a button until it detects it is running standalone. On
Android a plain tab can subscribe, though installing is still recommended: an uninstalled site loses
its subscription more readily.

### Turning push on

Settings → Notifications → **Push to this phone** → *Enable notifications*. This:

1. asks the browser for permission, from the click (both platforms require a gesture);
2. subscribes through the service worker, using the key the head generated on first use;
3. posts the subscription to the head, which validates the endpoint and both keys before storing it.

**Send a test** publishes through the real send path. A success means the push service accepted the
message; nothing on this side can confirm the phone showed it, and the answer says so rather than
claiming "delivered". The device list shows when each device was last reached, which is the only
evidence a subscription is still alive at the push service.

### What push cannot do

**Push cannot report the head being down.** A push is sent *by* the head. If the head dies, nothing
sends. That is what the dead man's switch and ntfy or Telegram are for, and why push sits beside them
rather than replacing them. Turn both on.

**A notification's link is the LAN address.** It is the URL this dashboard serves and it is not
adjusted for where the phone happens to be: at home a tap opens the service, away from home it will
not resolve unless a tunnel is up. Predictable beats clever, and a link that sometimes works is worse
than one that always points at the same place.

### The contact claim

Every push carries a `sub` claim: a contact the push service can hold the sender to. It is
`https://github.com/Mahyarrk/observer-frog` by default, and an `https://` URL is enough — no mailbox is
required.

This is worth knowing because a *fabricated* mailbox is rejected. `mailto:anything@localhost` returns
`403 BadJwtToken` from Apple, and the sender sees only a 403, which looks exactly like a bad key or a
wrong clock. If a push fails with 403 and the keys are fine, this claim is the thing to check.

### The certificate

Push requires HTTPS with a certificate the phone trusts. Both phones must trust the CA that signed
this head's certificate — on iOS, install the root profile and enable it under *Certificate Trust
Settings*; on Android, *Install a certificate → CA certificate*. Web Push refuses an untrusted
certificate, and the error it gives looks like a broken key, so check the certificate first.

## Backup and restore

Settings → **Backup**. Two buttons and no schedule, deliberately: this file contains the password
hash, the session secret, alert tokens, the TLS private key and the push key. **It is a password.**
Anyone holding it can take this machine's place, so it is never written automatically and never sent
anywhere.

*Download a backup* produces one `.tar` holding:

| member | why |
|---|---|
| `config.toml` | role, bind, services, alert routes |
| `status.db` | password, session secret, Telegram token, node names, ignored services, push subscriptions |
| `tls-cert.pem`, `tls-key.pem` | so every phone does not have to trust a new certificate |
| `vapid.pem` | losing it invalidates every push subscription |
| `token` | a tail's bearer token, if this machine has one |

Uptime history is **not** included. A restore brings back identity and configuration; nine megabytes
of somebody else's curve is not configuration, and including it is how backups stop being taken.

*Restore* refuses in this order, before writing anything:

1. an archive with no `status.db`;
2. a schema newer than this binary understands;
3. a member with a path in its name, or one that is not a regular file.

Then it copies the current database to `status.db.pre-import`, writes every member through a temp
name and a rename, and asks for a restart — the config, the database and the keys are all read at
boot, so a restore that claimed to take effect immediately would be lying. Key files are written
`0600` regardless of what the archive claims.

## How long the record lasts

Per-check rows are kept for **24 hours** and hourly counters for **30 days**. The head prunes
expired rows once an hour, on whichever node owns the database — a tail does not prune, because it
does not hold other machines' history.

That ceiling matters more than it sounds: a three-machine install writes roughly 120,000 check rows
a day, and without the prune the file grows without limit on hardware that may be an SD card. A node
removed from the roster keeps its 24 hours of raw rows until they expire on their own; there is
nothing to clean up by hand.

## Honest limits

Maintained around other work, so issues may sit for a while. GPU utilisation is not available on
macOS without root, and temperatures need elevation on Windows and lie on some desktops; both report
as unavailable rather than inventing a number. Process matching is name-based and will occasionally
surprise you. The catalog is a curated list, not a discovery engine.

## Endpoints

| path | purpose |
|------|---------|
| `/` | the dashboard |
| `/api/status` | current snapshot, never cached by the service worker |
| `/api/history?days=N` | incidents, uptime and KPIs |
| `/api/poll` | run one probe wave now; a second concurrent caller gets 409 |
| `/api/ignore` | POST `{id, ignored}` |
| `/api/health` | liveness |
| `/api/pair` | GET pending requests and paired machines; POST a request (a tail calls this) |
| `/api/pair/ask` | POST `{url}`: write the head and send the request in one call |
| `/api/pair/decide` | POST `{id, approve}`: the tick and the cross |
| `/api/pair/remove` | POST `{node_id}`: revoke one machine |
| `/api/heads` | scan the LAN for heads; never lists this machine |
| `/api/nodes` | machines this head knows about |
| `/api/node/name` | POST a display name for this machine |
| `/api/services`, `/api/services/add`, `/api/services/remove` | what this node watches |
| `/api/catalog` | the shipped service catalog |
| `/api/discover/services` | what is running on this machine right now |
| `/api/settings` | read or change role, interval, autostart |
| `/api/autostart` | read or set the boot service |
| `/api/report` | a tail posts here; bearer token required |
| `/api/push/subscribe` | POST a browser `PushSubscription`; validated before it is stored |
| `/api/push/unsubscribe` | POST `{id}` or `{endpoint}` |
| `/api/push/subscriptions` | the subscribed devices and the VAPID public key |
| `/api/backup/export` | GET a tar of this install |
| `/api/backup/import` | POST a tar back; refuses a newer schema and keeps `status.db.pre-import` |

Pairing routes are unauthenticated on purpose: the token is not a credential until someone
approves it. Anything else on the LAN can create a pending request, and only a click on the head
makes it real.

## Checking a machine without starting the server

```bash
./target/release/observer-frog metrics   # this host's numbers
./target/release/observer-frog status    # resolved config and database
```

## Tests

```bash
cd rust && cargo test        # 142 tests
```

Every behavioural rule in `docs/DESIGN.md` has a test named after it. One test does not check
behaviour at all: it runs a probe wave and fails if peak memory crosses 50 MB, because a small
footprint is the reason this port exists and nothing else would notice a regression in it.

## Why Rust

It began in Python. That original is frozen on the `python-v0.1` branch and is no longer part of this
tree. Rust replaced it for distribution: 2.6 MB, against 48 MB for a single-file Python executable
that antivirus software flags. `rust/parity.py` verifies the port against the frozen branch: both
builds on the same configuration, every endpoint, every service state, every response shape. They
serve byte-identical web assets. Memory is 8 MB against 40.
