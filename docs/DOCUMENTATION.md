# observer-frog

A small status dashboard that runs as one static binary and tells you when something you own stops
working. This is the manual: installing it, running it, how it decides what is up, and why it is built
the way it is.

If you only want it running, the [README](../README.md) is one page. Everything below is the part you
reach for later.

## Contents

**Getting it running**
- [Install](#install)
- [Update](#update)
- [Uninstall](#uninstall)
- [Backup and restore](#backup-and-restore)

**Using it**
- [How a node works](#how-a-node-works)
- [Adding a service](#adding-a-service)
- [Containers, through Portainer](#containers-through-portainer)
- [Services the catalog does not have](#services-the-catalog-does-not-have)
- [Status codes](#status-codes)
- [Pausing alerts](#pausing-alerts)
- [Certificate expiry](#certificate-expiry)
- [How long the record lasts](#how-long-the-record-lasts)

**Alerts**
- [Notifications](#notifications)
- [When a machine goes quiet](#when-a-machine-goes-quiet)
- [Push on a phone](#push-on-a-phone)

**Reference**
- [Endpoints](#endpoints)
- [Design decisions](#design-decisions)
- [Code map](#code-map)
- [Testing](#testing)

**About the project**
- [Roadmap and history](#roadmap-and-history)
- [The 0.8.0 plan](#the-080-plan-kept-for-the-reasoning)
- [Windows test sheet](#windows-test-sheet)
- [How this was built](#how-this-was-built)
- [Honest limits](#honest-limits)
---
## Install

The whole thing is one file with no runtime. The Linux build is statically linked, so it needs no
glibc, no libraries and no interpreter.

#### From a release binary

Download the file for your platform from the [releases page](https://github.com/Mahyarrk/observer-frog/releases):

| Platform | File |
|---|---|
| Linux x86-64 | `of-linux-x86_64` |
| macOS on Apple silicon | `of-macos-arm64` |
| Windows x86-64 | `of-windows-x86_64.exe` |

The Linux build is statically linked, so it needs no glibc, no libraries and no runtime. Copy it
somewhere durable and run it once:

```bash
chmod +x of-linux-x86_64
mkdir -p ~/.local/bin
mv of-linux-x86_64 ~/.local/bin/observer-frog
~/.local/bin/observer-frog --version
```

A first run with no config writes a default config, listens on **every interface**, and **installs
itself**, so the machine starts reporting again after a reboot without a second command. CPU, memory,
disk and uptime appear immediately and you start with no services, which is a working install, not an
empty one.

Two defaults worth knowing, because both changed from what earlier versions shipped:

| Setting | Default | Why |
|---|---|---|
| `bind` | `0.0.0.0` | a fresh install is reachable from the phone and from its head; the dashboard stays shut until the default password is replaced, so this is not an open door |
| autostart | on | `install` runs by itself on the first run; `--no-install` opts out for a throwaway run |

#### On Windows

The Windows binary is unsigned, so SmartScreen warns the first time you run it. Click **More info**,
then **Run anyway**; that is expected, not a damaged download.

```powershell
mkdir "$env:LOCALAPPDATA\Programs\observer-frog" -Force
Move-Item of-windows-x86_64.exe "$env:LOCALAPPDATA\Programs\observer-frog\observer-frog.exe"
& "$env:LOCALAPPDATA\Programs\observer-frog\observer-frog.exe"

# then, so it comes back on its own:
& "$env:LOCALAPPDATA\Programs\observer-frog\observer-frog.exe" install
```

**Double-clicking the exe** opens a wizard: it offers to install, with a path, a port and a bind you
can change. Run the same file again once something is installed and it offers **Repair**, **Uninstall**
and, when the file is newer than what is installed, **Upgrade**.

Uninstalling removes the service, the firewall rule, the database and the config. It leaves the exe
alone, because that file is the install media: you came to it to install, and you can come back to it
later to install again.

`install` registers a **logon task**, which starts the service when you sign in and stops it when you
sign out. A hidden launcher starts it, so no console or terminal window appears at logon; the tray
icon is how you know it is running. It is registered through the Task Scheduler cmdlets rather than `schtasks /Create`, because
the cmdlets grant the authoring user full control of the task and `schtasks` grants read and execute
only. That difference is the whole autostart switch: with a read-only task, disabling it from the
dashboard failed with `Access is denied`, because the service is not the task's author.

Turning autostart off in Settings disables the trigger without ending the current run, which is what
`systemctl disable` does on Linux. It runs at your own privilege: the catalog does not need elevation, so the task does not take
it. It also opens the dashboard ports in Windows Firewall across every network profile, because Windows
classifies a new Wi-Fi network as `Public` and a rule scoped to Private would never apply.

That has a consequence worth stating plainly: **a machine that is signed out is not reporting**, and its
head will say so. If the machine is a tail, pause that node on the head rather than expecting silence,
or use the indefinite pause so it stops alerting until you resume it.

Config lives in `%APPDATA%\observer-frog`, state and the database in `%LOCALAPPDATA%\observer-frog`.

A running node puts a frog in the notification area. Right-click it for **Exit**, which ends the
process; the logon task stays registered, so the next sign-in starts it again. The tray icon is the
only evidence the process is alive, since it has no window of its own.

Then let it start itself:

```bash
observer-frog install
```

That writes the service definition, points it at a copy of the binary and starts it. On macOS it is a
LaunchAgent. On Linux it is a user unit, and it needs lingering to start before anyone logs in:

```bash
loginctl enable-linger $USER
```

It installs as your own user, so it never asks for root and never writes into a system directory.

#### From source

```bash
git clone https://github.com/Mahyarrk/observer-frog.git
cd observer-frog/rust
cargo build --release
./target/release/observer-frog
```

Rust stable, no nightly features. First build takes a few minutes because `rusqlite` compiles SQLite
from source; after that it is fast.

#### Reaching it from a phone

A phone installing the web app needs an address it can dial, so change the bind from loopback to every
interface in Settings, then This Node, then Network. There are three choices and they are the whole of the
`bind` key: loopback, `0.0.0.0`, or one specific address. A head with both a LAN and a tunnel address
often wants the third.

For push notifications you also need HTTPS with a certificate the phone trusts. See
[Push on a phone](#push-on-a-phone).

---
## Update

`install` after a rebuild **is** the whole update. It copies the new binary to the stable path,
points the service at that copy and restarts it.

```bash
   # from a release
mv observer-frog-<platform> ~/.local/bin/observer-frog.new
chmod +x ~/.local/bin/observer-frog.new
mv -f ~/.local/bin/observer-frog.new ~/.local/bin/observer-frog
observer-frog install
```

```bash
   # from source
cd observer-frog && git pull
cd rust && cargo build --release
../target/release/observer-frog install
```

Never `cp` over a binary that is currently running. On Linux the write fails with `ETXTBSY`; on macOS
the process keeps serving the old file and the copy lands nowhere you can see. Write a `.new` file and
rename it, which is what `install` does for you.

#### Proving the update landed

`systemctl` saying `active` proves nothing about *which* build is running. Two checks settle it:

```bash
observer-frog --version                    # the binary on disk
curl -s http://127.0.0.1:8770/ | grep -o "of-[0-9]*"   # the page it serves
stat -c %y ~/.local/state/observer-frog/observer-frog  # newer than your build?
```

The dashboard carries a build tag in its footer. If the tag is older than the binary version, the
running process is holding a replaced file, and a restart will fix it.

On Linux, `ls -l /proc/$(pgrep -f observer-frog)/exe` with a `(deleted)` suffix means the same thing.

#### What an update never does

It never changes a setting. A new option ships with a default that reproduces the previous behaviour,
and an existing value is read as written. An upgrade that re-enabled a route you switched off, reset
your interval or rewrote a chosen value has taken a decision that was not its to make.

---
## Uninstall

```bash
observer-frog uninstall
```

Removes autostart, the binary at the stable path, and everything the tool stored: the state directory
with the database, the VAPID key and any TLS material, and the config file. Running it where nothing
is installed is not an error, so it is safe to repeat.

```bash
observer-frog uninstall --keep-data
```

Keeps the state directory and the config, and still removes autostart and the binary. Use it when you
plan to reinstall: the database holds your history, your pairings and your ignored services, and none
of that is rebuilt from scratch.

A copy of the binary you placed somewhere yourself, such as `~/.local/bin/observer-frog`, is not
deleted; the output names the path so you can remove it.

On Windows the same command ends and deletes the scheduled task, removes the firewall rule, and deletes
the state directory holding the binary, the database and the keys. `--keep-data` behaves as it does
elsewhere.

---
## Backup and restore

The Backup tab in Settings. Two buttons and no schedule, deliberately: the file contains the password hash, the
session secret, alert tokens, the TLS private key and the push key. **It is a password.** Anyone
holding it can take this machine's place, so it is never written automatically and never sent anywhere.

*Download a backup* produces one `.tar` holding:

| member | why |
|---|---|
| `config.toml` | role, bind, services, alert routes |
| `status.db` | password, session secret, Telegram token, node names, ignored services, push subscriptions |
| `tls-cert.pem`, `tls-key.pem` | so every phone does not have to trust a new certificate |
| `vapid.pem` | losing it invalidates every push subscription |
| `token` | a tail's bearer token, if this machine has one |

Uptime history is not included. A restore brings back identity and configuration; nine megabytes of
somebody else's curve is not configuration, and including it is how backups stop being taken.

*Restore* refuses in this order, before writing anything: an archive with no `status.db`, a schema
newer than this binary understands, and a member with a path in its name or one that is not a regular
file. Then it copies the current database to `status.db.pre-import`, writes every member through a temp
name and a rename, and asks for a restart. The config, database and keys are read at boot, so a restore
that claimed to take effect immediately would be lying. Key files are written `0600` whatever the
archive claims.

The database member is a `VACUUM INTO` snapshot rather than a plain copy, because a copy can catch a
half-applied transaction.

---
## How a node works

Every copy runs the same code. Two settings decide what leaves the machine:

| Setting | Default | What it does |
|---|---|---|
| `[serve] enabled` | `true` | Aggregates other machines, serves the dashboard, watches for their silence |
| `report_to` | empty | Where this machine sends its own results |

Serving with nothing in `report_to` makes it a head. Not serving, with a `report_to`, makes it a tail.
Neither makes it idle, which is a legal state: it still probes this machine and shows its own numbers,
and Settings says no head is paired.

Both are read while the process runs, so flipping one takes effect within seconds. There is no mode
switch and no second unit file, because a unit name that changes with a checkbox is a name a restart
cannot find.

Any number of tails can report to one head, and each keeps its own dashboard on its own machine. Three
copies on three hosts are three separate sockets, so the ports never collide.

#### Two ports

```toml
[serve]
port = 8770           # TLS here once a certificate is uploaded; for browsers
report_port = 8771    # plain HTTP; for tail reports only
bind = "127.0.0.1" # a serving node gets port + 1 when this key is absent; 0 turns it off
```

Both listeners run at once over the same state. The report port answers `/api/report` and nothing
else, and returns 404 for anything else rather than 403, because a 403 confirms a route exists.

#### Pairing

A tail is not handed a password. Discovery finds heads on the LAN; pairing turns one into a
relationship.

A first run writes `token_file` beside the config and generates the token there, so pairing works
without any setup step. Regenerating that file unenrols the machine: the head stores only a digest of
the token, so a new one has to be approved again.

```
tail:  finds a head, generates a token, asks to join
head:  shows the request in Settings with a tick and a cross
you:   click one
```

Until you click, the request is not a credential. The machine cannot report and does not appear in the
roster. Approving stores the token's digest, so the token never travels from head to tail and a stolen
database hands nobody a working credential. Removing a machine deletes the enrolment, and it has to
ask again.

**Proposing is public; reading is not.** `POST /api/pair` is unauthenticated on purpose, because a
proposed token is not trust yet: anyone on the LAN can create a pending request, and only a click
makes it real. The `GET` on the same path lists every enrolled machine, with ids, names, addresses
and intervals, so it sits behind the session like everything else. `/api/pair/decide` and
`/api/pair/remove` need a session too; they are the tick and the cross.

**Every machine needs its own `[node] id`.** The default is `local`, which is fine for one machine and
collides as soon as a second one keeps it. The head refuses the second approval rather than quietly
replacing the first machine's row, and the error names the id, so give the newcomer its own
(`[node] id = "laptop-2"`). Re-pairing the same machine with the same token is not a collision.

#### What survives

The head stamps arrival time, so a tail with a wrong clock cannot corrupt the record. Reports are
idempotent, so a retry over a flaky link changes nothing. A tail that stops reporting has its services
marked `unavailable`, never `down`, and you get one notification per node rather than one per service.

A node that stops acting as head forgets every other machine: roster, history, enrolment. That is a
real unpairing, not a pause.

---
## Adding a service

There is a catalog of 43 common self-hosted things, each with a default port and a signature that
proves you are looking at it. The list is small on purpose: an entry is data, and a wrong entry costs
more than a missing one.

```bash
observer-frog catalog             # everything available
observer-frog catalog monitoring  # one group
observer-frog add syncthing       # prints a config block
observer-frog add 9router --port 20127   # you moved it off the default
observer-frog add sonarr --instance 2    # a second copy
```

Paste the block into `config.toml`, or use the same actions in Settings, under Services, which probes the
candidate before writing it. A running server picks the change up without a restart.

When you override the port in that form, the **https** box beside it changes the scheme. A service
moved behind a reverse proxy almost always needs it: the catalog entry for Vaultwarden is plain HTTP
on 80, so watching it on 8443 without that tick leaves the probe speaking cleartext to a TLS listener
and it never recovers.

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

Config lives at `~/Library/Application Support/observer-frog/config.toml` on macOS,
`~/.config/observer-frog/config.toml` on Linux, and `%APPDATA%\observer-frog\config.toml` on Windows.

#### Six kinds of probe

Every catalog entry compiles to one of these, and you can write any of them by hand.

| probe | asks | example |
|---|---|---|
| `http` | does it answer, and does it look like itself | `http://127.0.0.1:8384/rest/noauth/health` |
| `tcp` | is the port accepting connections | `127.0.0.1:5432` |
| `process` | is a matching command line running | `dockerd` |
| `file_age` | was this file written recently | `~/backups/.last-run` |
| `file_json` | does a field in this JSON hold this value | `~/.state.json` plus `proxy.node` |
| `push` | did the job call in within its window | a crontab line curling `/api/beat/<id>` |
| `portainer` | is this container running, as Portainer reports it | Portainer's URL plus a container name |

A service may also name an `iface`, which is not a probe of its own. When a process probe misses, the
named interface is checked for the `UP` flag, because WireGuard ships as a userspace process on one
platform and a kernel interface on another.

`process` covers things with no port: a sync client, a VM, a job that never opens a socket. It is
best-effort, because a hung process still reads as present. When that distinction matters, put an
`http` probe on the same service as well.

`file_age` is the honest probe for anything periodic. "Did it run in the last fifteen minutes" beats
"is a process alive right now", which flaps every time a job finishes and exits.

An `http` entry carries a signature, checked against the body, the final URL or the `Server` header.
Without one, whatever happens to be listening on the default port gets reported as your service.
macOS AirPlay holds port 5000, which is why this is not a nicety.

Four states, and the difference matters: `up` answered and proved itself, `degraded` answered but not
as expected, `down` did not answer, `unavailable` means this machine cannot ask the question at all.
Unavailable is never rendered as down and never counted as downtime.

#### Ports that fight

Some software does not use the port the catalog expects, and the honest fix is a port override rather
than editing the catalog. Two that bit on a real machine:

- v2rayA listens on `2017` for its web UI and only takes `20170`/`20171` once a node is connected. On a
  box already running Xray on those ports, install v2rayA and never connect a node there.
- Anything defaulting to `443` will collide with a web server. Give it its own port in its own config.

#### TOML ordering

A key written after a `[table]` header belongs to that table. This puts `report_to` and `discover`
inside `[node]` where nothing reads them:

```toml
[node]
id = "server"

report_to = "..."      # wrong: this is node.report_to
discover = true        # wrong: this is node.discover
```

Put bare keys first. When a tail reports nothing, `observer-frog config` prints the resolved config and
the role it adds up to, which is the first thing to read.

---
## Containers, through Portainer

Docker is not a probe. Reading its socket needs the docker group or a privileged container, and this
program installs as your own user on purpose. Portainer already holds that access and answers over
HTTP, so it is the door: **Portainer** is a catalog entry like any other, and with `[portainer]`
configured its containers also appear in the add list.

```toml
[portainer]
url = "https://127.0.0.1:9443"
token_file = "/home/you/.config/observer-frog/portainer.key"
```

The key is a file, never a value here, for the same reason the node token is: a config file with a
secret in it is a config file that gets committed. Create one in Portainer under **My account**, then
Access tokens**, and `chmod 600` the file.

Adding a container writes an ordinary service, so it gets the same card, the same pause and the same
history as everything else. Its state comes from Portainer's API, and Portainer itself is worth
watching too: if it stops, every container card goes `unavailable` with a reason rather than
pretending each container died.

One listing serves every container on the machine, refreshed at most every eight seconds, so ten
containers cost one request per wave rather than ten.

## Services the catalog does not have

Two entries at the top of the add list, in their own accent, cover what a catalog cannot: something on
a port nobody wrote an entry for, and a job that has no port at all. Neither is discoverable. A custom
check has no default port, and a push monitor has no target to dial.

#### A custom HTTP service

Name it anything, give it a port and a path, and you are watching it. The name may repeat a catalog
name; the port on the card is what tells two of them apart.

The **Must contain** field is optional, and that is the difference from a catalog entry. A shipped
entry has to prove it is what it claims, or any listener on its default port becomes "Sonarr". Here you
typed the port after looking at your own machine, so the burden is yours. Leave the field blank and the
card says **no signature**, so a check that only proves something answered does not pass as verified,
and the status code becomes the test: `200-299`. Fill it in with a word from the page and the check is
as strong as a catalog entry.

```toml
[[service]]
id = "my-blog"
name = "My Blog"
group = "Custom"
probe = "http"
target = "http://127.0.0.1:8081/status"
contains = "my blog"
ports = "8081"
```

#### A scheduled job on Windows

A job with no port reports in the same way a cron job does, with `curl`. Windows has no cron, so a
Task Scheduler action runs a `.bat` that calls the beat endpoint:

```bat
@echo off
curl -s -X POST http://head:8771/api/beat/nightly-backup
```

Register it once, and the monitor goes stale on its own if the job stops firing:

```powershell
schtasks /Create /TN "nightly-backup" /TR "C:\scripts\backup.bat" /SC DAILY /ST 03:00 /F
```

There is no Task Scheduler integration in the product and there will not be one. The `.bat` is the
whole answer, and it keeps the job's own scheduling out of this program's business.

### A push monitor

For a cron job, a systemd timer, or a script on a machine where nothing can be installed. Nothing is
dialled. Your job calls a URL when it finishes, and a missing call is the failure:

```bash
curl -fsS -X POST -H "Authorization: Bearer <secret>" \
  http://<this-machine>:8771/api/beat/my-nightly-backup
```

The secret is shown **once**, when you add the monitor; only its digest is stored. It goes on the report
port because a script has no session and must not need one.

Choose how often a beat is expected. A beat older than that interval plus a grace period reads `down`,
and the card names how long it has been since the last one. This is a stronger check than watching for
a process, because "the job ran and said so" beats "something with that name exists".
---
## Status codes

```toml
expect_status = 200            # this code only
expect_status = [200, 301]     # these
expect_status = ["200-299"]    # a range
```

An `expect_status` that is set **decides**, including against the codes that normally count as
answering. Asking for 200 and receiving 401 now reads degraded, where it used to read up: the mismatch
a signature exists to catch was being reported as healthy.

Catalog entries leave it unset on purpose. They prove identity by signature, so the code adds nothing,
and two of them answer 401 unauthenticated.
---
## Pausing alerts

The pause dropdown offers 15 minutes through 24 hours, plus **Until I resume**. A timed pause is stored
as the moment it ends, so a restart cannot restart the clock. An indefinite pause is a sentinel rather
than a very distant date, because the card would otherwise draw a countdown of decades.

The header carries a **Pause** menu: 15 minutes up to 24 hours, and Resume.

A pause silences messages. Pausing a machine covers every service on it, which is the reboot case;
pausing one service covers that service alone, and it matches the id exactly, so `syncthing` does not
silence `syncthing-8385`. It does not stop the probes, because the samples are what prove the machine
came back. A service that fails during a pause still shows `down` on the card, and if the window closes
while it is still down you get one message saying so, which is what stops a planned reboot from hiding
a real outage.

The deadline is stored as an absolute moment, so a restart does not restart the clock, and the card
carries how long is left rather than disappearing.
---
## Certificate expiry

An https service's card shows when its certificate runs out: `HTTP 200 · cert expires in 12 days`.

Under 21 days the card turns amber, which is when a renewal is a task rather than an emergency. Under
seven the wording counts down. A certificate that cannot be read produces `cert unreadable` and leaves
the service state alone, because a failed handshake must not make a working service look broken.

The check costs one TLS connection per https service per day. A certificate's expiry does not move
between polls, so re-reading it every thirty seconds would spend a connection on an unchanging fact.
Uploading a new pair clears the cache immediately, since you just changed the thing being described.
---
## How long the record lasts

Per-check rows are kept for 24 hours and hourly counters for 30 days. The head prunes expired rows once
an hour, on whichever node owns the database; a tail does not prune because it holds nobody else's
history.

That ceiling matters more than it sounds. A three-machine install writes roughly 120,000 check rows a
day, and without the prune the file grows without limit on hardware that may be an SD card. A node
removed from the roster keeps its 24 hours of raw rows until they expire; there is nothing to clean up
by hand.

---
## Notifications

Configure them in the Notifications tab of Settings. That tab exists only on a head, because the head already
sees every machine's services and a tail notifying too would duplicate every message.

Routes are ntfy, a generic webhook, a Telegram bot, and push to an installed phone. Each has an enable
tick and a proxy opt-in. ntfy adds a topic, Telegram takes a bot token and an approved chat, and push
has no config block at all because a subscription is a device that asked to be told rather than an
address you type in.

A service only alerts once it has failed four polls in a row, about two minutes at the default
interval. One slow probe is not an outage.

**Send a test** publishes through the real route code, so a test that succeeds means production will.
The button only appears on a route that is switched on.

Unticking a route keeps everything you typed and stops sending. **Clear** deletes the block and asks
twice.

#### The config it writes

```toml
[[sink]]
type = "ntfy"
enabled = true
url = "http://ntfy.example.net"  # your own, or empty for https://ntfy.sh
topic = "observer-frog"
token_env = ""                      # name of an env var holding a bearer token, if needed
use_proxy = false                   # send this route through the proxy named below
http_proxy = ""
socks_proxy = ""
```

```toml
[[sink]]
type = "webhook"
enabled = true
url = "https://hooks.example.net/frog"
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
which is how a route you switched off comes back to life on the next save.

#### The dead man's switch

A tail can tell when its head stops answering, and that is the one failure a head cannot report about
itself. The heartbeat is the report it already sends, so nothing new is polled.

| Observed | What happens |
|---|---|
| `200` | head is up, nothing sent |
| any other answer | head is alive but refusing, usually pairing or role; one `degraded` message |
| no answer for 300 s | head is down; one `down` message |

Each transition sends one message, so a head that stays down for an hour produces one alert. Only a
`200` counts as up: a 401 or 503 proves the head is alive and refusing, which is a different fault with
a different fix. A recovery has to be observed, because a head that returns and dies inside the
threshold was never up.

The threshold is fixed at 300 seconds and the poll interval is bounded between 15 and 60, so the worst
case is five missed pings. Neither number is derived from the other, which keeps the rule readable.

One thing it cannot do: it needs another machine to notice, and a notifier that is not on the dying
head. A single-machine install with ntfy on the same box will not tell you the process died, and the
tab says so rather than leaving it to be discovered during an outage.

#### The proxy setting

The Proxy tab in Settings collects an HTTP endpoint and a SOCKS endpoint. Alerts reach their servers through the
HTTP one. Off is the default on purpose: an alert routed through the tunnel it is watching goes quiet
during exactly the outage you wanted to hear about. A loopback target is never proxied whatever the
switch says.

---
## When a machine goes quiet

A machine that stops reporting has its services marked `unavailable`, never `down`, and the card says
how long since it was last heard from. Silence is not the same as failure: a laptop whose wifi dropped
has not had eleven services crash.

The alert names what is missing rather than pretending nothing happened: `workshop stopped reporting · 14
services unknown`.
---
## Push on a phone

The dashboard is a web app: a manifest, a service worker and every icon a Home Screen asks for. It
installs on both phone platforms, and once installed it receives notifications while closed.

| | Android (Chrome) | iOS (Safari) |
|---|---|---|
| How | browser offers "Install app", or the menu, then Add to Home screen | Share, then Add to Home Screen |
| Then | open from the launcher | open from the Home Screen |
| Push from a tab | works, but unreliable | not at all |

**An iOS Safari tab cannot receive a notification.** Only a Home Screen install can, over a trusted
certificate, with the permission prompt raised by a user gesture. The Push card shows install steps
instead of a button until it detects it is running standalone. On Android a tab can subscribe, though
an uninstalled site loses its subscription more readily.

#### Turning it on

Settings, Notifications, Push to this phone, then Enable notifications. That asks the browser for
permission from the click, subscribes through the service worker using the key the head generated on
first use, and posts the subscription to the head, which validates the endpoint and both keys before
storing it.

Send a test publishes through the real send path. A success means the push service accepted the
message; nothing on this side can confirm the phone showed it, and the answer says so rather than
claiming delivery. The device list shows when each device was last reached, which is the only evidence
a subscription is still alive.

#### The certificate

Push needs HTTPS with a certificate the phone trusts. The product terminates TLS and never issues,
renews or generates one; you import the pair in the TLS tab of Settings with two file pickers.

Both phones must trust the CA that signed the head's certificate. On iOS, install the root profile and
then enable it under Certificate Trust Settings, which is a separate step people miss. On Android,
Settings, Security, Encryption and credentials, Install a certificate, then CA certificate.

The CA has to be X.509 version 3 with `Basic Constraints: CA:TRUE`. iOS accepts a version 1 root with
no extensions and Android silently refuses one, so it looks like the file does nothing. Check before
distributing:

```bash
openssl x509 -in ca.crt -noout -text | grep -E 'Version|CA:TRUE|Certificate Sign'
```

Generate the root from a config file, which is what forces version 3:

```bash
cat > ca.cnf <<'EOF'
[req]
distinguished_name = dn
x509_extensions = v3_ca
prompt = no
[dn]
CN = Observer Frog CA
[v3_ca]
basicConstraints = critical, CA:TRUE
keyUsage = critical, digitalSignature, cRLSign, keyCertSign
subjectKeyIdentifier = hash
EOF
openssl req -x509 -newkey rsa:2048 -nodes -sha256 -days 3650 \
  -keyout ca.key -out ca.crt -config ca.cnf
```

Then sign a leaf for the head, listing every address it will be reached on:

```bash
cat > leaf.ext <<'EOF'
authorityKeyIdentifier = keyid,issuer
basicConstraints = CA:FALSE
keyUsage = digitalSignature, keyEncipherment, dataEncipherment
extendedKeyUsage = serverAuth
subjectAltName = @alt
[alt]
IP.1 = 192.0.2.50
IP.2 = 127.0.0.1
DNS.1 = localhost
EOF
openssl req -new -newkey rsa:2048 -nodes -keyout head.key -subj "/CN=192.0.2.50" -out head.csr
openssl x509 -req -in head.csr -CA ca.crt -CAkey ca.key -CAcreateserial \
  -out head.crt -days 365 -sha256 -extfile leaf.ext
openssl verify -CAfile ca.crt head.crt
```

A certificate with no extensions at all is version 1, and the TLS library rejects it. A leaf whose SANs
miss one of the addresses fails on that machine with a warning that reads like a broken server.

Prove the pair before uploading it, against what the head actually presents rather than the files you
just wrote:

```bash
echo | openssl s_client -connect HOST:8770 2>/dev/null | openssl x509 -outform PEM > live.pem
openssl verify -CAfile ca.crt live.pem
```

Once a certificate is stored, the dashboard port answers **both**. One socket, and the first byte
decides: `0x16` opens a TLS handshake, anything else is an HTTP request. Plain `http://` therefore keeps
working, and a page served that way says so on the login screen:

> You are on **http**, so this password crosses the network in the clear. Use **https** unless you are
> here because the certificate is not working.

It warns rather than refusing, because the plain leg exists for exactly the day the certificate is
wrong, expired, or not trusted by the phone in front of you. A backup route that will not take the
password is not a backup route.

The report port is untouched and stays plain.

#### The contact claim

Every push carries a `sub` claim: a contact the push service can hold the sender to. It is the project
URL by default and an `https://` address is enough; no mailbox is needed.

This matters because a fabricated mailbox is rejected. `mailto:anything@localhost` returns
`403 BadJwtToken` from Apple, and the sender sees only a 403, which looks exactly like a bad key or a
wrong clock. If a push fails with 403 and the keys are fine, check this claim.

#### What push cannot do

**A push is sent by the head.** If the head dies, nothing sends. That is what the dead man's switch and
ntfy or Telegram are for, and why push sits beside them rather than replacing them.

**A notification's link is the LAN address.** It is the URL the dashboard serves and it is not adjusted
for where the phone happens to be: at home a tap opens the service, away from home it will not resolve
unless a tunnel is up. Predictable beats clever, and a link that sometimes works is worse than one that
always points at the same place.

---
## Endpoints

| path | purpose |
|---|---|
| `/` | the dashboard |
| `/api/status` | current snapshot, never cached by the service worker |
| `/api/history?days=N` | incidents, uptime and KPIs |
| `/api/poll` | run one probe wave now; a second concurrent caller gets 409 |
| `/api/ignore` | POST `{id, ignored}` |
| `/api/health` | liveness |
| `/api/pair` | pending requests and paired machines; POST a request |
| `/api/pair/ask` | POST `{url}`: write the head and send the request in one call |
| `/api/pair/decide` | POST `{id, approve}`: the tick and the cross |
| `/api/pair/remove` | POST `{node_id}`: revoke one machine |
| `/api/heads` | scan the LAN for heads; never lists this machine |
| `/api/nodes` | machines this head knows about |
| `/api/node/name` | POST a display name for this machine |
| `/api/services`, `/api/services/add`, `/api/services/remove` | what this node watches |
| `/api/catalog` | the shipped service catalog |
| `/api/discover/services` | what is running on this machine right now |
| `/api/settings` | role, interval, autostart |
| `/api/autostart` | the boot service |
| `/api/report` | a tail posts here; bearer token required |
| `/api/push/subscribe`, `/api/push/unsubscribe`, `/api/push/subscriptions` | device subscriptions and the VAPID key |
| `/api/backup/export`, `/api/backup/import` | the tar, both ways |
| `/api/auth/status`, `/api/auth/login`, `/api/auth/logout` | the session |

40 dashboard routes. The report port serves `/api/report`, `/api/health` and `/api/beat/<id>`, and
answers 404 to
everything else.

Each machine needs its own `[node] id`. A first run derives one from the hostname
(`Mahyars-Mac-mini.local` becomes `mahyars-mac-mini-local`) rather than writing the shared `local`,
because the head keys its roster on that id: two machines with the same id replace each other, which
shows up as one device in the list, no device picker, and services flickering between them.

The pairing *proposal* is unauthenticated on purpose: the token is not a credential until someone
approves it. Listing the roster and approving a request both need a session.

Auth gate order matters, because each step protects the next: a report-port connection is restricted to
report routes, a non-API path serves the static shell (the login page has to load before a cookie
exists), public routes pass, then a missing session gets 401, then a session still on the default
password gets 403 everywhere except changing it. The default password is not a way to read the
dashboard.

---
## Design decisions

These are the rules the code is shaped around. If the code and this list disagree, one of them is a bug.

1. **Rust, one crate, no runtime.** A static binary per architecture. It began in Python; that original
   is frozen on the `python-v0.1` branch.
2. **One binary, two independent settings, no mode.** Serving and reporting are read separately at the
   moment they matter.
3. **Native only, never a container.** A container sees its own cgroup, not the host's memory, and needs
   `--pid=host` and `--net=host` to see real sockets.
4. **Push over pull.** The head stamps arrival time and every report carries node identity. No sequence
   numbers, no store-and-forward.
5. **Services are data, not code.** A catalog entry compiles to one of six probe kinds.
6. **Ports are not identities.** Every `http` entry carries a signature fragment and the parser rejects
   an entry without one.
7. **Exposure.** Loopback by default, one bearer token per node on ingest, 64 KB body cap, no wildcard
   CORS on writes. TLS terminates from a file the operator supplies.
8. **Two schemes, two audiences.** A machine holds a token and no session; a person holds a session and
   no token. Neither can do the other's job.
9. **A listener knows what it is.** Both ports run one router, the route policy is an exhaustive match,
   and a dashboard route asked of the report port answers 404 rather than 403.
10. **SQLite** with WAL mode, `busy_timeout`, one short-lived write connection per transaction.
11. **Poller discipline.** Fixed-rate ticks, one process snapshot per wave. A wave that overruns its
    interval is dropped and logged, never stacked.
12. **Every probe result is `(state, detail, latency_ms)`.** Unprivileged or unsupported reads as
    `unavailable`, never `down`.
13. **Detail strings are capped at ~120 chars** before storage or notification.
14. **`ignored` means "I know about this".** It silences alerting, removes the service from uptime and
    MTTR, and is the amber half of the History counters.
15. **Config hot reload on mtime.** Adding a service never requires a restart.
16. **Role is a setting, not an install profile.** A node can become a head while it runs, without a
    restart and without a second unit file.
17. **One unit name per machine.** The role is never part of the service identity.
18. **A version never changes a setting.** Covered above, and it applies to every part of the
    configuration rather than notifications alone.
19. **Bounded intervals.** `poll_interval` is 15 to 60 seconds, refused rather than clamped, because a
    clamp hides a disagreement between the file and the behaviour.

#### Invariants

Each has a test named after it.

| | Rule |
|---|---|
| I1 | Down only after 4 consecutive failures; recovery is immediate on the first healthy poll |
| I2 | A service absent from an authoritative payload is `no longer reporting` after 4 absences |
| I3 | An empty payload is a broken poll, not N simultaneous deaths |
| I4 | First sighting seeds state silently |
| I5 | `ignored` services never alert and never repeat, and leave uptime, MTTR and incident counts |
| I6 | The ignored flag is read at serve time, never baked into a snapshot |
| I7 | Every route renders the same event; ntfy sends headers, a webhook sends JSON |
| I8 | No notifier goes through a proxy unless the operator ticks it and names the endpoint |
| I9 | Self-monitoring starts only after the socket is bound |
| I12 | One process snapshot per wave; never block the poller on file parsing |

Frontend:

| | Rule |
|---|---|
| F10 | Network-first shell, **network-only `/api/*`**, `caches.match()` always awaited |
| F11 | No service data in persistent browser storage; only preferences persist |
| F13 | No CDN fonts, because the app has to work offline |
| F14 | `100dvh`, safe-area insets, tap targets of at least 44 px, no hover-only affordances |
| F15 | Dark by default; `prefers-reduced-motion` respected |
| F16 | The cache name is versioned and old caches are deleted on activate |
| F17 | Settings is live, not loaded once, and a live refresh must not overwrite a field with focus |
| F18 | Nothing visible in the app switcher; the dashboard is covered when backgrounded |

The storage rule is worth spelling out. The payload names every service and every machine on the
network, which is exactly what the operator password protects, so it must not survive in
`localStorage`, the Cache API or IndexedDB where an unauthenticated visitor could read it. The shell
stays cached so the app launches instantly; the data is fetched. A cold launch shows a neutral view
until the LAN answers.

#### Discovery and pairing

LAN discovery is UDP 8790: a broadcast query, one answer per node carrying its dashboard URL and, only
when it acts as head, its report port. A node always advertises its dashboard port so every machine is
findable; the report port is what says whether it will take reports.

The advertisement carries the configured bind address verbatim, including `0.0.0.0`, because that is
the honest description of what the node listens on. It is not an address anyone can dial, so the
**receiver** substitutes the sender's address from the packet header. The advertisement states the port
and the packet states the address, which keeps the substitution correct per path: the LAN address over
the LAN, the tunnel address over WireGuard, with no configuration and no guessing.

An instance never lists itself as a head to pair with, and results are keyed on the responder's address
rather than its URL, because every node advertises the same wildcard string.

#### Web push, three decisions that are not obvious

**The encryption crate is a protocol shell with no cryptography of its own.** With default features off,
its auto-init is an empty function and the first encrypt panics with "cryptographer not initialized". A
build succeeds and `ldd` reports a static binary, so the failure is invisible until a real alert is
sent. `src/push/backend.rs` supplies the missing piece: P-256 ECDH, HKDF-SHA256 and AES-128-GCM from
pure-Rust crates, no openssl and no ring. The test that matters is an executed encrypt-then-decrypt
round trip, not a compile.

**Push is not a sink.** A sink is an address the operator types in; a subscription is a device that
asked to be told. Push therefore has no config block, no type in the config file and no entry in the
notification route cards. It is delivered when subscriptions exist and is silent when there are none.
Head-only, because a tail has no key and no rows worth sending.

**A dead endpoint is deleted, a broken one is not.** 404 and 410 mean the subscription no longer
exists, so the row goes immediately: retrying burns the push service's patience for an endpoint that
will never work. 401, 403, 429, 500 and transport failures keep the row, because deleting a device
because a server had a bad minute is how a phone stops being notified without anyone noticing.

---
## Code map

One binary. No modes. A node is whatever its two settings say it is at this instant.

```
                    ┌──────────────────────────────────────┐
                    │  browser / phone PWA                 │
                    └───────────────┬──────────────────────┘
                                    │ https, session cookie
                    ┌───────────────▼──────────────────────┐
                    │  DASHBOARD listener (:8770)          │
                    │  server::route(), 37 routes         │
                    └───────────────┬──────────────────────┘
                                    │ one shared App
   ┌────────────────────────────────┼────────────────────────────────┐
┌──▼──────────────┐   ┌─────────────▼────────────┐   ┌───────────────▼────┐
│ poller thread   │   │  App (snapshot, counters,│   │ REPORTS listener   │
│ sample()        │──▶│  poll lock, notifier)    │◀──│ (:8771, plain)     │
└──┬──────────────┘   └─────────────┬────────────┘   └────────▲───────────┘
   │ probes::run()                  │ state::apply_wave()      │
┌──▼──────────────┐   ┌─────────────▼────────────┐   ┌────────┴───────────┐
│ probes.rs       │   │ state.rs → SQLite        │   │ other machines     │
│ http/tcp/       │   │ + incidents + rollups    │   │ (tails) reporting  │
│ process/iface/  │   └─────────────┬────────────┘   └────────────────────┘
│ file_age/       │                 │ changes
│ file_json       │   ┌─────────────▼────────────┐
└─────────────────┘   │ notify.rs → sinks        │
                      │ ntfy | webhook | telegram│
                      └──────────────────────────┘
```

16,010 lines of Rust across 31 modules. `index.html` is 6,093 lines and `sw.js` is 119, both embedded
in the binary at build time.

| File | What it is |
|---|---|
| `main.rs` | CLI dispatch; every subcommand starts here |
| `config.rs` | TOML to validated structs, and the watcher that reloads on mtime |
| `probes.rs` | The six probe kinds; every "is it up" answer comes from `run()` |
| `poller.rs` | One wave: process snapshot, bounded concurrency, memory attribution |
| `state.rs` | The state machine: confirmations, incidents, rollups, transitions |
| `db.rs` | Schema v13, the migration ladder, retention |
| `server.rs` | The HTTP server, every route, auth gate, TLS upload, static assets |
| `runtime.rs` | Threads: poll wave, silence sweeper, advertisement |
| `notify.rs` | Event rendering, digest, rate limit, the senders |
| `push/` | VAPID, payload encryption, send, endpoint bookkeeping |
| `backup.rs` | The tar export and the fail-closed import |
| `tail.rs` | Build a report, post it, classify the answer |
| `ingest.rs` | Head side of a report: token to node, parse, apply |
| `silence.rs` | A quiet node becomes `unavailable`, never `down` |
| `auth.rs` | bcrypt password, HMAC session cookie, constant-time compare |
| `settings.rs` | Surgical TOML editing; every GUI write goes through here |
| `pair.rs`, `discover.rs`, `lan.rs` | Pairing, socket probing, UDP discovery |
| `catalog.rs` | The shipped catalog, embedded at build time |
| `install.rs` | LaunchAgent or systemd user unit, one name for both roles |
| `metrics.rs` | The device card: cpu, memory, disk, thermal, uptime |
| `watchdog.rs` | The dead man's switch: three states, three signals |

#### The path a sample takes

**A wave begins** on the poller thread. It refreshes the config if the file's mtime moved, runs one
probe wave, applies the results to the database, swaps the snapshot, submits changes to the notifier,
and reports onward if this node is a tail. One thread does both roles, which is why a head that also
reports does not probe twice: the wave it just ran is the report.

**`poller::sample`** takes one process snapshot for the whole wave, so N services cost one scan rather
than N. It spawns twelve scoped workers, sorts results back into configuration order so the dashboard
does not reshuffle, and attributes memory in priority order: the PID holding the port summed with its
children, then a process whose executable name matches the service id and only if exactly one does,
then nothing. A literal zero would claim "uses no memory", which is a claim nobody measured. The card
renders a dash instead.

**`probes::run`** is the only place that answers "is this up". The poller calls it, the GUI's
verify-before-add calls it, and nothing else should.

**`state::apply_wave`** turns answers into history. It returns a change only on a real transition, which
is what stops a flapping service paging every wave. A subtle one: `up` and `degraded` are both
"answering", so a `degraded` to `up` move is recorded but produces no alert, because alerting on it
would page for a file one second past its threshold.

**`notify.rs`** collapses silence first (seventeen services going quiet on a node is one message), then
buffers a digest so a mass outage becomes one page, then applies a hard ceiling of six messages per
minute so a flapping service cannot silence your phone by filling it. One sink failing never suppresses
another.

**`ingest::handle_report`** checks the declared length against 64 KB, refuses if this node is not
head, resolves the token by digest with a constant-time compare, checks the report's node matches the
token's node, parses, applies. The head's alert routes are attached to every response including 401,
403, 413 and 503, because the case that most needs a message is the one where the head is not serving.

**`watchdog.rs`** lives on the tail, because only a tail observes the reports it sends. It uses
monotonic instants rather than wall clock, so a laptop that suspends for two hours does not wake into a
false alarm. The classification is a type, not string matching, because the difference between a 401
and a timeout cannot be expressed safely by reading prose.

#### Things that will bite you

Every entry here cost real time once.

`index.html`, `sw.js` and `catalog/services.toml` are embedded in the binary at build time. Any change
to them needs a `cargo build`, and a binary that looks unchanged will silently serve the old shell and
make a correct fix look broken.

The `hidden` attribute loses to an explicit `display`. One global `[hidden]{display:none !important}`
is the fix, not per-component overrides.

`sysinfo` on macOS returns an empty command line for every process unless you ask it for the command
line explicitly, and the probe then finds nothing while every process service reads down. That is why
the process table comes from `ps -Ao` instead: `sysinfo` cannot read the command line or memory of a
process owned by another user, so on a real machine most services would be unreadable for no reason a
user can act on.

`statvfs` over-reports APFS usage about ten times on macOS, so disk comes from `df -k`.

The TLS library panics on first use unless a crypto provider is installed explicitly.

A process probe excludes its own PID and every ancestor. Without that, a probe launched from a shell
whose command line contains the word matches the shell and every service reads up for ever.

A `process_match` needle is a substring of the whole command line, so a short product name matches the
backend, the tooling and the shell wrappers around it. Count what it matches before trusting it:

```bash
ps -Ao args= | grep -F '<needle>' | grep -vF grep | wc -l
```

Never `cp` over a running binary. Write `.new` and rename.

When code has two entry points, a bug report has to name which one the running binary reaches. The
poller's process branch once answered from its own snapshot instead of calling the probe dispatcher, so
WireGuard read down for five and a half hours while the same config, same binary and same data
answered up through the other path.

#### Where to change what

| You want to | Change |
|---|---|
| add a probe kind | `probes::run`'s match arm and `PROBES` in `config.rs` |
| add a notification channel | `SINK_TYPES`, a publisher in `notify.rs`, a branch in the dispatcher, a field in the settings writer, a card in `index.html` |
| add a service to the catalog | `catalog/services.toml` only |
| add an API route | the match arm in `server::route` and `DASHBOARD_ROUTES` |
| change the schema | a new `if version < N` block in `db::init`, bump the constant, and a test that climbs from the previous version |
| change a setting from the GUI | a key in `settings::apply`, then wire it in `index.html` |
| change how a service is rendered | `catalog::to_toml`, never a hand-formatted block anywhere else |

#### Known gaps

The route test compares the route list against a hardcoded count and against the report-port list, but
never scans the router's match arms, so a route added to the router without being classified still
passes. The list is correct today; the check is decorative.

A notification's secret can leak through a transport error, because the HTTP client's error strings
embed the request URL and Telegram's bot token lives in that URL's path. The token is scrubbed before
logging. Any future channel that puts a secret in a URL must do the same.

---
## Testing

```bash
cd rust && cargo test        # 345 tests
```

Every rule in the invariants table has a test named after it. One test does not check behaviour at all:
it runs a probe wave and fails if peak memory crosses 50 MB, because a small footprint is the reason
this port exists and nothing else would notice a regression in it.

#### Testing against a live install

Never let a test touch the operator's real database. A temporary `--config` path isolates settings, not
state, because `db_path` is a separate setting that defaults to the production database. A test that
ran `passwd --reset` against a live config rewrote the operator's real password three times while every
run reported success.

```toml
   # own database, own state
[node]
id = "test"
[serve]
bind = "127.0.0.1"
port = 8799
report_port = 8798
db_path = "/tmp/of-test/status.db"
```

Also: never run `passwd` against a live config, never call an auth endpoint with write intent as a probe
(a real login attempt against a live install locks you out after five failures), and kill the child
before deleting its directory.

`rust/parity.py` compares this build against the frozen Python original on `python-v0.1`, field by
field, with the volatile counters excluded. It is only useful against that branch; the two suites were
never meant to be counted against each other.

---
## Roadmap and history

Shipped so far:

| Version | What landed |
|---|---|
| 0.1 | One binary, one config, five probe kinds (a sixth, `push`, came in 0.7.5), catalog, PWA dashboard |
| 0.2 | Two machines: head aggregates, tail reports, dual listener |
| 0.3 | Install and autostart, Settings GUI, service RAM on cards, silence and 413 gates |
| 0.4 | Role switching as a live setting, pairing with approval, one unit name, discovery |
| 0.5 | Operator sign-in, listener identity, TLS upload from Settings, scheme discovery |
| 0.6 | Notification routes in Settings, a dead man's switch, bounded interval |
| 0.6.1 | Ubuntu 26.04 support, discovery merged on every path, retention that runs |
| 0.6.2 | Telegram through a BotFather bot |
| 0.6.3 | SimpleX, built and then withdrawn |
| 0.6.4 | Thirty days of uptime from an hourly rollup |
| 0.6.5 | SimpleX deleted entirely; a new service appears without a reload |
| 0.6.6 | Install writes a default config on a clean machine; bind is a three-way choice |
| 0.7.0 | Delivery off the poll thread; alerts name devices; web push on both phone platforms; Backup |
| 0.7.1 | A device name set in Settings now persists, including for the head's own machine |
| 0.7.5 | Custom HTTP services and push monitors; pause windows; re-alerting; certificate expiry; status codes as a list |
| 0.7.6 | Burst alerts name the device and the time; the chart refetches when the node changes |
| 0.7.7 | Catalog ports match each project's own default; uninstall removes what it installed |
| 0.7.8 | A fixed 7-day chart with grey for missing hours; silence alerts name the device and time |
| 0.8.0 | Windows: logon task, firewall rule on every profile, per-platform catalog, indefinite pause, GUI installer |
| 0.8.1 | A machine pause silences its own services; alert stamps are per machine; TLS upload is staged, not half-applied |
| 0.8.2 | No window at logon: the task starts through a hidden launcher; a machine pause covers its own services; TLS upload is staged |
| 0.8.3 | Every machine has its own node id and report token; plain HTTP keeps answering when a certificate is loaded; a head gets a report port by default; a port override can pick TLS; a manual refresh reads the file rather than the boot copy; a config write that does not move its mtime still reloads; two dependency advisories closed |
| 0.8.4 | Disk and certificate alerts, both off until asked for; a disk needs two marks so it cannot flap at the line; a certificate speaks at 21 days and again at 7 |
| 0.8.5 | `observer-frog doctor` names what is wrong without changing it; `verify` proves a backup before the day it is needed; a service can carry its own poll interval |
| 0.8.6 | Quiet hours on a schedule, silence without stopping the probes; the pause control moves onto the machine's own card and counts down to the second; a nightly copy of this install's archive in Google Drive, under the operator's own OAuth client |
| 0.8.7 | Containers, read through Portainer and shown as children of its card; five distinguishable failure states instead of one vague "down"; start, stop and restart behind a password; Docker finally offered on Linux; a container row stacks so its controls are reachable on a phone, takes a display name, and stays open across a poll; a renamed node finally shows its new name on its own card |
| 0.8.8 | Eleven more services known by name on Linux, each signed by something the product itself says: Jellyfin's public info endpoint, Home Assistant's manifest, and for Stalwart the keys its own login page writes into local storage. A process check now has to name the engine: `docker` also matched a podman container's `docker-entrypoint.sh`, which put a green Docker card on a machine with none |


**0.8.8 is the current release.** 345 tests, one source tree, three platforms, three published binaries.

Two dependency advisories were closed here and the details are worth keeping: `libsqlite3-sys` through
`rusqlite` (CVE-2026-119375) and `crypto-bigint` through `p256` (RUSTSEC-2026-0387, timing
variability). The second is the code that encrypts web-push payloads, so the upgrade was proved by the
RFC 8291 known-answer test rather than by a green build. `p256` 0.14 renamed the SEC1 trait and dropped
its random generator; the migration is recorded in the push module's comments.

What 0.8.3 is really about is the tag catching up to the code. Between 0.8.2 and this release fourteen
commits shipped without a version, which meant two different binaries both answered `--version` with
`0.8.2`. A version number that names two builds is not a version number.

### What 0.8.4 and 0.8.5 added

**0.8.4, the two things that could hurt silently.** Both were already measured and neither could
reach a phone: the disk percentage has been on every card since 0.7, and a certificate has turned its
card amber at three weeks since 0.7.5.

- `disk_alert_pct` with `disk_clear_pct` for hysteresis. **Off by default.** One mark alone flaps: a
  disk hovering at 90% would alternate between two messages forever, so the clear mark defaults to
  five points below the alert and is clamped so it can never sit above it.
- `cert_alert`, which speaks at **21 days and then at 7**, per service, reusing the daily cached read
  the probe already makes. Two messages, not a daily reminder, and only when a certificate gets
  *worse* than the last thing said about it. A renewal is silent.
- Both go through the same pause filter as an outage. That filter compared node ids against service
  tags once and silenced nothing, so a test asserts a machine pause holds these back too.

**0.8.5, diagnosable by someone who is not the author.**

- `observer-frog doctor` runs eight read-only checks. The one it exists for is which *process* holds the
  dashboard port: a stale binary serving an old build answers every request identically to a correct
  one, and that question cost hours here. It also names a head with no report port, which is the fault
  that once made every head invisible to discovery.
- `observer-frog verify <backup.tar>` opens an archive, compares its schema against this binary,
  prints row counts for the tables that carry history, and stops before writing anything. Exit 0
  restorable, 1 refused with a reason, 2 unreadable.
- `every_s` per service. A `file_age` probe watching a nightly job does not need to run every 30
  seconds to report the same age. A service that is not due keeps its last recorded state: not looked
  at is not the same as down.

### What 0.8.6 added

**Quiet hours.** `[[quiet]]` windows, edited with two time fields and seven day toggles at the bottom
of the Notifications tab, the shape of a phone alarm, because that is the mental model an operator
already has. The whole set is written at once: a schedule is a list, and merging a list by key is how
two windows quietly become one. A saved schedule takes effect without a restart, because the notifier
is handed the fresh windows on the next wave.

They are evaluated every wave, silencing alerts and never the probes. The distinction matters: `state::apply_wave` does not consult them, so samples keep
landing through a window. A schedule that stopped polling would make the uptime chart lie about the
hours it was quiet, which is the one thing a monitor must not do.

Evaluated in **local time**, because an operator types the hour they go to bed and a UTC rule would
shift twice a year. A window may **cross midnight**: `23:00` to `01:00` breaks the obvious
`now >= start && now < end` test, so when the end is earlier than the start the window wraps and the
day test applies to the day it *opened*. A malformed window refuses the config rather than being
skipped, because a schedule that silently fails to parse means alerts at 3 a.m.

The filter lives inside `submit_events` beside the pause filter. That placement is deliberate: every
path arrives through that one function, so a rule written at a call site would be missed by the paths
that do not pass through it, which is exactly how the machine-pause defect happened in 0.8.1.

**The pause control moved.** It was a nine-option labelled dropdown in the header, competing for width
with the node selector. It is now a glyph on the machine's own card, in the action slot that already
held a status pill, and while paused the pill itself reads `Paused, 41:07`. A card that silently
loses its status reads as broken monitoring rather than as a deliberate silence.

It counts **to the second**, off the timestamp the server returned rather than a client-side counter,
so a reload mid-pause shows the truth instead of restarting. Rounding to whole minutes was wrong in a
way that looked like a freeze: the chip sat on `42m` for sixty seconds at a time. Only the paused
chips are rewritten each tick, because redrawing the card would tear down an open popover every second.

**Google Drive.** A checkbox and a Connect button in the Backup tab. Connect runs the loopback consent
on its own thread, because it blocks on a browser for up to five minutes and a synchronous route would
freeze the dashboard mid-click. The token is stored at mode 0600 beside the database, so restoring the
state directory restores the credential too.

The nightly run is **a date comparison, not a timer**: `last_backup_date < today`, and only after the
configured hour. Keying on the date is what makes a machine asleep at 03:00 catch up when it wakes
instead of skipping the night. A failed run records nothing, so the next wave retries; a token Google
refuses stops attempting altogether, because a dead credential is not something a poll fixes.

The upload half is `rclone-gdrive-rust`, a sibling crate with no async runtime and no borrowed
credentials.

**The operator brings the OAuth client.** Google only grants Drive access to an application with a
client id, so one has to exist; it must be the operator's. An earlier build shipped rclone's published
client, which made the consent screen read "rclone" and left the feature at the mercy of another
project's rate limits, and then their retirement of it. Both halves are now enforced rather than
merely hidden: `Connect` returns 409 and the nightly checkbox is refused in `settings::apply` while no
client is configured, because a schedule that cannot run is a promise the interface should not accept.
The client id is public and is echoed back to fill the field; the secret never is, only whether one is
set.

### What 0.8.7 added

**Containers come from Portainer, not from a socket.** The observer installs as the operator's own user
and `/var/run/docker.sock` is `root:docker 660`; adding that user to the `docker` group would make a
monitor root-equivalent. Portainer is a separate service that has been given the access deliberately,
so it is the door: `GET /api/endpoints`, then
`GET /api/endpoints/{id}/docker/containers/json?all=1`. One request per wave for every container,
cached eight seconds.

**Five states, because one install produced four of them in an afternoon.** An endpoint list of `[]`
(no environment created), a 404 from a container call, a socket Portainer could not read, a refused
key, and a Portainer that was not running all used to be "no containers". They now read:

| State | Card |
|---|---|
| listing | `6 containers, 6 running` |
| no environment | *Portainer has no environment set up* |
| socket unreadable | *Portainer cannot read Docker's socket* |
| key refused | *Portainer refused the key* |
| unreachable | *no answer from Portainer* |

Containers render as `unknown` while the card carries the fault, never as six confident reds blaming
the containers for a dashboard being down.

**Nothing is hardcoded.** No container names, no count, no compose project, no endpoint id (a real
install numbered its environment **6**, not 1). Actions are derived from the state Docker reports:
`running` offers stop and restart, a stopped container offers start.

**Alerting.** One message per stop, cleared on recovery, never repeated on a timer. A crash loop is
silenced for 30 minutes after the first message. A container that was already stopped when the process
started is a baseline, not news, which is what keeps a reboot quiet.

**Controls are three verbs and require the password again.** `kill` is not among them: `stop` already
sends SIGKILL when its grace period expires, so a separate verb would only skip the grace. Stop and
restart pass `t=30` through Portainer's proxy rather than Docker's 10-second default, which is the one
thing this does better than Portainer's own UI. A grant is bound to one container and one action,
expires in 60 seconds, and is spent by its first use whatever the outcome.

**Docker is a catalog entry on Linux.** It probes the process (`dockerd`), never the socket, and its
green means *the engine is running*. It says nothing about the containers inside, which is what the
Portainer card is for.

### Deliberately not doing

Decided against, and recorded so they are not re-argued.

Prometheus export: no demand and a second metrics surface to keep correct. Multi-head or failover: one
head, always; two heads are two dashboards, not a cluster. Container packaging: a container cannot see
host processes or the host's memory, and the entire point is measuring the real machine.
Store-and-forward: a buffer is a second database with its own failure modes. A certificate authority:
the product terminates TLS, it does not issue or renew. A free-form probe builder: the catalog exists so
that a card means a known thing. Arch Linux: rolling release moves the runtime underneath a static
binary tested against a snapshot, and the failure mode is subtle rather than loud.

#### Open

Windows is scheduled as 0.8.0, moved back from 0.7.5. Graph granularity, per-service against per-node,
is not settled and is not urgent. Push client and VAPID storage were settled during 0.7.0 and are
recorded in the design section above.

---

The plan that produced 0.7.5 is kept below verbatim, because the reasoning behind a change is worth
more than the changelog line it turns into.

**Why this version:** the catalog decides what this program can see. Twenty-three entries is a short
list, and every service not on it is invisible to the dashboard. No amount of curating that list fixes
it, because the set of things people run is unbounded. So this version adds a way in for the two cases
the catalog cannot cover: a service with a port that nobody has written an entry for, and a job that
has no port at all.

Four smaller things ride along, and three of them are defects rather than features.

### Done when

An operator adds a service that is not in the catalog, by name and port, and watches it go up and down.
An operator adds a cron job or script, copies a URL into their crontab, and gets one alert when the job
stops running. A certificate that expires in twelve days says so on the card. A pause button silences a
machine for an hour and it resumes by itself. A service that stays down keeps reminding you. And the
401 bug is gone: a service answering 401 when the config asked for 200 no longer reads up.

---

### The defects first, because they are already live

#### D1. `expect_status` is silently overridden

`probe_http` has two branches that disagree. In the 2xx/3xx branch an explicit `expect_status` is
honoured; in the 4xx/5xx branch `ALIVE_CODES` wins regardless:

```rust
if ALIVE_CODES.contains(&code) { return result(STATE_UP, …) }   // 401 is UP even if you asked for 200
```

So the one case a signature is meant to catch, a service that is up but not the one you think, reads
green. Fixed as part of the status-list work below.

#### D2. A burst alert reports the wrong number

`Digest::drain` takes at most `max_items` (12) and renders `"{n} services down"` from what it took. With
fifteen services down, the operator is told twelve. The count has to be the true count.

#### D3. `expected_off` is a promise nothing keeps

The field parses, survives the API round trip, and no code reads it. The catalog comment says it
excludes a service from uptime; nothing does. The behaviour it described is what `ignored` already
provides, so the field is removed and the comment corrected. Deleting a dead field is the honest fix;
wiring a second mechanism that duplicates one already on the card would be worse.

---

### W1. Two new kinds of addable thing

Both live at the **top of the add dropdown**, in their own neon treatment, above the catalog entries.
They are tools rather than services, so they are never discovered and the scan is untouched.

The picker currently renders `catalogEntries` in one flat loop. It gains a fixed header block rendered
before that loop: two rows, both with `svc-opt-custom` styling (an accent border and accent text, not a
new colour system), and both opening a form rather than writing a block immediately.

#### Custom HTTP service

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

#### Custom push monitor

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
one. `/api/beat/<id>` is allowed by the report listener through `REPORTS_PORT_PREFIXES`, alongside
the exact routes `/api/report` and `/api/health`. A second beat-style route goes in that prefix list,
not in the exact-route one.

The probe reads no socket and makes no connection. It compares the stored beat timestamp against
`interval + grace` and returns `up` or `down`. That is the shape of `watchdog.rs`, which is the
existing proof that a missing beat is a state, not an error.

State lives in `service_state.last_detail` (a beat epoch) and `since_ts`, so no new table is needed.
When a push service is removed, its digest row goes with it.

---

### W2. Certificate expiry, checked daily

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

### W3. Pause windows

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

### W4. Re-alerting while down

A service down at midnight and still down at nine delivered one message. It now repeats, and the
bookkeeping is per machine, so a repeat for one host's `syncthing` does not hold back another's.

- **Interval: 6 hours**, from the last message sent rather than from the transition, so a restart in
  the middle does not fire six messages at once.
- **It survives a restart.** The last-sent time is stored, not held in memory.
- **It goes through the same rate limiter** as everything else, so a re-alert cannot be the thing that
  trips the ceiling.
- **One message per re-alert cycle, not per service.** A burst re-alert is the same rendering as a
  burst alert: the count, not the names.

#### The digest rewrite (D2)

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

### W5. Status codes as a list

```toml
expect_status = [200, 301, 302]
expect_status = ["200-299"]
expect_status = 0            # unchanged meaning: any code that answers
```

- Parsed to `Vec<u16>`, ranges expanded at load, empty means "any".
- **`ALIVE_CODES` stops overriding an explicit expectation.** That is D1: if `expect_status` is set,
  it decides, and 401 in `ALIVE_CODES` only applies when no expectation was given.
- The detail string names what was wanted: `HTTP 401 (wanted 200-299)`.

#### Catalog entries stay loose; a custom check without a signature does not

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

### W6. Card changes

Every custom card shows its port. Catalog cards already do; the custom ones need it because two
services may share a name.
A custom http service whose signature field was left blank carries `no signature` beside its port.
`unavailable` says how long: `last heard from 14 min ago` dates itself and needs no legend.
The silence alert counts what is missing: `workshop stopped reporting · 14 services unknown`.
"Unknown" is the honest word and it pre-empts the question.
Settings carries one line: a machine that stops reporting shows its services as unavailable, not
down, because silence is not the same as failure.

---

### Order of work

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

### Tests that must exist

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

### Deliberately not in this version

- **Discovery of custom entries.** They have no default port; the operator supplies one. The scan finds
  official entries only, unchanged.
- **`ureq` 3.** The expiry check uses its own handshake rather than paying for a migration.
- **Per-service notification routing.** Every route still receives every event.
- **Windows.** 0.8.0, gated on a machine existing to test against.
- **A signature for push monitors.** There is nothing to verify: the beat itself is the proof.

### Open questions settled while writing this

The dropdown placement, the neon treatment, the discovery boundary, the per-service secret, the
absolute pause deadline, and the 6-hour re-alert interval were all decided before this document was
written. What remains genuinely open is the certificate handshake: whether `rustls` in the current
dependency set can read `notAfter` without a new crate, which is the first thing to check when W2
starts, and if it cannot, W2 is where the extra dependency is argued for.
---
## The 0.8.0 plan, kept for the reasoning

The first port that is not Unix. Everything below is scoped to make the existing product run on
Windows, not to add to it. Same binary, same dashboard, same six probe types, same five ways of being
notified, same install/uninstall contract. Where Windows has no equivalent for something, the answer is
"document the workaround", not "build a new feature".

Two versions after this one are already named, and both constrain the design here: 0.8.1 adds a
Portainer API connection, 0.8.2 adds Google Drive for backup uploads. Neither is built now, but two
decisions in this plan exist to keep them cheap later. They are called out where they appear.

---

#### Status

| Package | State |
|---|---|
| W1 platform field | **done**, field, filter, 4 entries tagged, 3 tests |
| W2 install / is_installed / uninstall | **code complete, untested on hardware** |
| W3 host metrics | done in the spike (`sysinfo::Disks`) |
| W4 probes | need the Surface: docker and wireguard entries |
| W5 indefinite pause | **done**, `-1` sentinel, 2 tests |
| W6 documentation | **done**: install, uninstall, `.bat` recipe, unsigned warning |
| Hardware test sheet | 12 steps, in this file under [Windows test sheet](#windows-test-sheet) |

#### Done when

1. `observer-frog.exe` runs on a clean Windows 11 machine with no Rust toolchain, no Visual Studio and
   no admin rights at run time.
2. `install` registers a logon task, adds the firewall rule, copies the binary, and the dashboard
   answers on the LAN after the operator signs in.
3. `is_installed` reports the truth, from the scheduler and from the port, not from a file existing.
4. `uninstall` removes the task, the rule, the state directory and the binary. `--keep-data` keeps the
   state and the config, as it does on the other two platforms.
5. The service catalog offers only what plausibly exists on Windows.
6. Both roles are exercised on Windows: tail reporting to a Unix head, and head receiving from a
   Windows tail, with notifications configured in head mode only.
7. Tested on real hardware. Not "it compiles".

---

#### What is already true

Established on the Surface before this plan was written, with evidence:

| Thing | State |
|---|---|
| Cross-compile from the Mac | works: `x86_64-pc-windows-gnu`, mingw-w64, 4.6 MB PE32+ |
| Runs on real Windows | yes, `--version` and a serving dashboard |
| Reaches the LAN | yes, 200 from the Mac, once bound and permitted |
| `localtime_r` | replaced with `localtime_s` |
| `statvfs` | replaced with `sysinfo::Disks` |
| Pairing token entropy | `BCryptGenRandom` instead of `/dev/urandom` |
| Config path | `%APPDATA%\observer-frog\config.toml` |
| Database path | `%LOCALAPPDATA%\observer-frog\status.db` |
| Logon task survives session end | proven for a SYSTEM task; the logon variant is the one we ship |

Already fixed and on `main`: the three platform calls above. Nothing else in the port has started.

---

#### Decisions taken, with the reasoning that will not be re-argued

**Logon task, not SYSTEM.** Windows is not a server platform for this product; it will be off, asleep
or signed out most of the time. A SYSTEM task at boot would be always-on and always-exposed for no
benefit. The logon task runs as the operator, keeps state in their profile, and needs no elevation to
run. The cost is accepted deliberately: when the machine signs out, it stops reporting, and the head
will say so. **The burden of pausing a Windows node is on its operator**, and 0.8.0 gives them the
tool for it (see W5).

**Catalog is per platform.** The services offered are the ones that exist on the platform looking at
them. Hermes is verified on the Linux laptop, on the Mac mini, and on the Surface for Windows;
a card for something that cannot exist is worse than no card, because it reads "down" forever.

**No Windows-specific services.** Service Control Manager and Defender were considered and dropped.
A Windows card catalog would be a different product. The 23 existing entries, filtered, plus the five
probe types, is the whole scope.

**No Task Scheduler integration for job monitoring.** A scheduled job on Windows reports in by calling
`/api/beat/<id>` from a `.bat` file, exactly as a cron job does with `curl`. Documented, not built.

**Privilege does not matter for this catalog.** At user level Windows hides the executable path and
command line of processes you do not own, which at first looked fatal. It is not: the process probe
falls back to the process *name* when the command line is empty, and only five catalog entries use
process probes at all, all of which the user owns. Measured on the Surface: 64 readable process names
and all 293 services without elevation, against 187 and 295 elevated. The catalog does not need the
difference.

---

#### W1. Platform field on catalog entries

One field on `catalog::Entry`, defaulting to "all platforms" so no existing entry changes behaviour on
macOS or Linux.

```toml
[[catalog]]
id = "v2raya"
os = ["linux"]
```

A missing `os` means everywhere. The picker filters by `std::env::consts::OS`. The `catalog` CLI
subcommand filters the same way, because a Windows operator reading `observer-frog catalog` and seeing
`v2raya` is the same lie in text form.

**Cost of getting this wrong:** a Windows user adds Syncthing from the catalog and it works, because
the entry is http. They add `xray` (process probe, pattern `xray run`) and it can never go up. So the
filter is about honesty, not capability.

Tagging the 23 existing entries is data work, done against evidence: an entry is `linux` if the service
is Linux-shaped (systemd unit, `/usr/local/bin` path, Linux-only port), `macos` where the match string
is a macOS path (`Hermes.app/Contents/MacOS/Hermes`), and untagged where the service genuinely runs
anywhere (syncthing, ollama, nginx, ssh, terraria).

**For 0.8.1:** the same field is what keeps a Portainer card from appearing on a machine that has no
Portainer. Nothing to build now, but do not design the filter as a Windows special case.

**For 0.8.2:** the backup file this version produces is the thing that will be uploaded to Drive, so
nothing about its format may become platform-specific. It is already one `.tar` of config, database,
TLS pair and VAPID key, and `backup.rs` builds it the same way everywhere. Windows must not add a
second archive shape; the only Windows-shaped question is file locking, since a running process holds
the SQLite file and a live backup has to read a consistent snapshot.

#### W2. Install, is_installed, uninstall

`rust/src/install.rs` returns `"autostart is not implemented on {os}"` from three places: `unit_path`,
`render`, and the service-definition wrapper around them. `install`, `is_installed` and `uninstall`
already exist and dispatch by platform, so Windows joins them. Verified by grepping the source, not from
memory.

##### install
1. Resolve the state directory (`%APPDATA%\observer-frog`) and the binary's stable path inside it.
2. If there is no config, write the default one, as every platform does.
3. Copy the running binary to the stable path. **Never over a running one**: on Windows the rename
   succeeds and the old process keeps serving the replaced file, which reads as "the update did
   nothing". Write `.new` and rename, which is what the other platforms do.
4. Register the logon task:
   ```
   schtasks /Create /TN "observer-frog" /TR '"<stable>.exe" serve' ^
     /SC ONLOGON /RU "<user>" /RL LIMITED /F
   ```
   `ONLOGON` + `LIMITED` is the decision above. `/IT` is deliberately not used: it requires the task
   to run only in an interactive session, and the point of the task is to start without one.
5. Add the firewall rule. **Profile `Any`, not `Private`.** A Windows 11 machine that joins a Wi-Fi
   network for the first time is categorised `Public`, and a rule scoped to Private then never applies
   while everything else looks correct. This cost a full diagnosis during the spike; the installer
   must not repeat it.
   ```powershell
   New-NetFirewallRule -DisplayName "observer-frog" -Direction Inbound ^
     -Protocol TCP -LocalPort <port>,<report_port> -Action Allow -Profile Any
   ```
6. Verify by probing `/api/health` on loopback. An installer that reports success without a live
   probe is the defect that made `is_installed` lie before (see below).

##### is_installed
Query the scheduler **and** probe the port. A task that exists but whose process is dead is not
installed, and a process running from a hand-started exe is not installed either. The Settings
checkbox reads this, and it previously snapped back to "on" after every refresh because it was reading
a file's existence.

##### uninstall
Order matters, because the last step deletes the binary that is doing the deleting:
1. End and delete the task (`schtasks /End`, `/Delete`).
2. Remove the firewall rule by display name.
3. Delete the state directory, which holds the stable binary, the database and the keys.
4. With `--keep-data`, skip step 3 and say what was kept.
5. Name any copy of the binary outside the state directory rather than deleting it, as on macOS and
   Linux.

The process cannot delete its own `.exe` while running. Since `uninstall` runs from the stable copy,
step 3 must either run after the task is gone and tolerate a locked file, or schedule the deletion.
**This is the one genuinely Windows-shaped problem in the plan** and the implementation should be
written against the real machine, not reasoned about.

#### W3. Host metrics

`metrics.rs` already has three `disk_usage` implementations after the spike, and `sysinfo` supplies
CPU, memory, uptime and the network counters. Nothing to add.

Explicitly **not** added: battery level, GPU, temperatures. The other two platforms do not report them
and this port does not get new features. The existing honest-null behaviour covers the gap.

#### W4. Probes

Counted from the catalog: 23 entries, of which **13 http**, **5 tcp** and **5 process**. There is no
`docker` probe type. Docker is a *process* entry whose match string is `com.docker.backend`, a macOS
name. All five types work by construction, with one caveat to verify on hardware:

| Probe | Windows note |
|---|---|
| http | unchanged; `sysinfo` and `ureq` are platform-neutral |
| tcp | unchanged |
| process | matches on command line, falls back to the process name when the command line is unreadable (this is what makes user-level operation sufficient) |
| (docker) | Not a probe type: `docker` is a **process** entry matching `com.docker.backend`, which is the macOS daemon name. On Windows the Docker Desktop backend is a different executable, so this entry is tagged macOS-only or given a per-platform match. **Decide with evidence from the Surface.** |
| wireguard | `wireguard-go` is the userspace process on macOS; Windows uses the WireGuard service. Same problem as docker. The catalog entry already has an optional `iface` fallback for exactly this, and Windows would use the adapter name. |

W1's platform field is the clean answer to both: tag what does not apply, rather than guess a match
string for a service nobody has installed yet.

#### W5. Pause gets an indefinite option

The pause menu is a dropdown of fixed durations, stored as an absolute deadline, and `paused_ids` only
counts a pause whose value is in the future. "Indefinite" has to fit that model rather than sit beside
it.

**The sentinel is `-1`, not `0`.** Checked against the code: `0` already means "resume now" in three
places, so it cannot also mean "forever".

```rust
// db.rs set_pause
if until_ts <= now() {  DELETE the row  }        // any past deadline resumes
```
```rust
// server.rs /api/pause
if minutes <= 0 { /* resume now */ }
```
```js
// index.html
setPause(parseInt(b.dataset.min, 10) || 0)       // non-numeric becomes 0 = resume
```

So the change touches four places, and each needs its own test:

| Place | Change |
|---|---|
| `db.rs` `set_pause` | `-1` writes the row instead of deleting it |
| `db.rs` `paused_ids` | `-1` counts as paused; today any value ≤ now is filtered out |
| `db.rs` `paused_until` | returns nothing for `-1`, so the card draws no countdown |
| `index.html` | the option, and the `|| 0` coercion must not swallow it; label reads `paused indefinitely` |

A far-future timestamp is not an alternative: the card renders a countdown, and "paused for 27 years"
is not a thing a person should read.

This is the one item in 0.8.0 that touches alerting, and it exists because a Windows machine that is
off most of the day would otherwise page its head on every logout. It is also useful on the other
platforms for a machine under repair, which is why it belongs in the product rather than in a Windows
branch.

#### W6. Documentation

- Install and uninstall sections for Windows, in the same wiki shape as the others.
- The `.bat` recipe for a scheduled job that reports in, next to the cron recipe.
- An honest note that a logon task stops when the machine signs out, and that the operator should
  pause the node rather than expect silence.
- The release notes must say the binary is unsigned. Windows SmartScreen will warn on first run, and
  an explanation is better than a surprise.

---

#### Tests

Every rule gets a test, as on the other platforms. The Windows-specific ones:

| Test | What it pins |
|---|---|
| `a_missing_os_field_means_everywhere` | default behaviour unchanged for macOS and Linux |
| `the_picker_offers_only_this_platform` | an entry tagged `linux` is absent on Windows |
| `the_task_command_quotes_a_path_with_spaces` | `C:\Program Files\...` must not split into two arguments |
| `uninstall_keeps_data_when_asked` | `--keep-data` semantics match the other two platforms |
| `an_indefinite_pause_never_expires` | the sentinel does not read as expired |
| `a_timed_pause_still_expires` | the existing behaviour survives the change |

The route-classification test that scans `route()` match arms already catches a new endpoint added
without a classification, so a Portainer route in 0.8.1 will fail loudly there.

The scheduler and firewall calls cannot be unit-tested honestly. They get a manual verification script
written against the Surface, and the plan is not done until it passes on hardware.

---

#### Order of work

1. W1 platform field and the tags. Small, and it makes everything after it honest.
2. W5 pause sentinel. Independent of Windows, and needed before the first Windows tail reports.
3. W2 install/uninstall against the real machine, one function at a time, verified by hand each time.
4. W3 and W4 verified on hardware, with the docker and wireguard entries decided by evidence.
5. W6 documentation, last, so it describes what exists.
6. Release as 0.8.0 with a third binary, `of-windows-x86_64.exe`, named and documented like the others.
   The existing two are `of-linux-x86_64` and `of-macos-arm64`, and the install commands depend on
   those names, so the Windows one follows the same pattern.

---

#### Deliberately not in this version

- A Windows service (as opposed to a logon task). Rejected above.
- SCM, Defender, Hyper-V or any other Windows-only catalog card.
- Task Scheduler awareness for job monitoring. A `.bat` that curls is the answer.
- Battery, GPU or temperature metrics.
- Code signing. Costs money, needs a certificate, and the honest warning in the docs is enough for a
  product distributed from GitHub releases.

**Deferred, not cancelled: a GUI installer.** Wanted eventually (a next / choose-path / install wizard),
but not in 0.8.0. When it comes, the shape is settled: a *thin wrapper* that unpacks the same binary and
calls the existing `install` code, so the wizard never reimplements the logic. Two facts to remember
for that version:

- **An unsigned installer looks worse than a zip.** SmartScreen shows a full-screen warning with a
  hidden "More info" link, so the first impression of a GUI install is a scary dialog. Sign it, or
  document the warning honestly. A zip a user unpacks never triggers it.
- **Install per user**, in `%LOCALAPPDATA%\Programs\observer-frog`, which pairs with the logon task
  and needs no elevation. `C:\Program Files` would need admin on every update.
- It becomes a fourth build artifact, so the release checklist grows by one verification step.

---

#### Open, to settle with evidence on the Surface

1. Does the logon task start the service when the machine wakes from sleep without a re-login, or only
   after a real sign-in? This decides whether a sleeping tablet stops reporting.
2. Can a running `observer-frog.exe` uninstall itself on Windows, or does the binary have to be
   renamed before deletion? Determines the shape of W2's last step.
3. Which process name does Docker Desktop actually use on Windows, and does its entry deserve a
   Windows match string at all?

---

### The 0.8.1 plan, kept for the reasoning

The wizard shipped, and this is the plan that produced it. It is here rather than in a separate file
because a plan in a second document drifts from the manual that describes what exists, and the
reasoning behind the *shape* of the wizard (one executable, per-user, no elevation) is still the
argument anyone proposing a change has to answer.

One executable. Double-click it and you get a wizard; run it with an argument and you get the CLI you
already have. Uninstalling cleans the installation and leaves the exe alone, because the exe is the
install media rather than part of what gets installed.

This is a Windows front end over the functions that already exist. `install`, `is_installed`,
`uninstall` and `stable_binary` do the work; the wizard only asks questions and reports outcomes.

---

#### Status

| Package | State |
|---|---|
| W1 entry split | **done**: `wants_wizard`, console attach, tested |
| W2 three screens | **done**: Install, Manage, Result |
| W3 uninstall keeps the media | **done**: canonical-path guard, tested |
| W4 CLI must not regress | **done**: smoke tests, non-Windows build has no GUI |
| W5 size and startup | **measured**: 4.6 to 6.9 MB, not the 9 to 11 projected |

#### Done when

1. Double-clicking `observer-frog.exe` on a machine with nothing installed opens a wizard offering to
   install, with a path, a port and a bind to confirm.
2. Installing writes per user, needs no elevation, and starts the service without a terminal.
3. Running the same exe again on an installed machine offers **Repair**, **Uninstall** and, when the
   running binary differs from the installed copy, **Upgrade**.
4. Uninstall removes the task, the firewall rule, the state directory and the config, and the exe that
   was run still sits where it was, runnable again.
5. `observer-frog install`, `uninstall --keep-data`, `serve`, `passwd` and every other subcommand behave
   exactly as they do today on all three platforms.
6. A non-Windows build is byte-for-byte the same behaviour as today: no GUI code compiled in, no new
   dependency, no size change.

---

#### Measured before planning

| Fact | Value |
|---|---|
| egui (`eframe` 0.29, glow, no default features) cross-compiles to `x86_64-pc-windows-gnu` | confirmed |
| Bare egui exe on that target | **5.9 MB** |
| Current `observer-frog.exe` | **4.6 MB** |
| Build time with egui from cold | ~4m30s on the Mac |

So the Windows binary goes from roughly 4.6 MB to roughly 9 to 11 MB. That is the price of a GUI in
one file, and it is worth stating in the release notes rather than being a surprise.

---

#### W1. The entry point splits, without forking the program

`main` currently parses argv and dispatches. Windows gains one decision before that:

```
no arguments + Windows + a desktop session
    -> wizard (eframe)
anything else
    -> today's CLI, untouched
```

Three rules that keep this from becoming two programs:

- **The GUI is a module, not a mode.** It calls the same `install::install`, `install::is_installed`
  and `install::uninstall`. A bug in installing is still caught by the existing tests.
- **`#![windows_subsystem = "windows"]` must not hide the CLI.** With that attribute a console build
  prints nowhere. The fix is `AttachConsole(ATTACH_PARENT_PROCESS)` on the CLI path, so a terminal run
  still shows output, and a double-click shows the wizard.
**stdout stops being enough.** Every `println!` in the install path also has to reach the wizard, so
the smallest honest change is a `report` sink that either prints or appends to the wizard's log pane,
decided once at startup.

#### W2. The wizard itself

Three screens.

Install is the only one with questions:

| Field | Default | Notes |
|---|---|---|
| Install location | `%LOCALAPPDATA%\Programs\observer-frog` | per user, no elevation |
| Port | `8770` | |
| Bind | `0.0.0.0` | with a line saying the dashboard stays shut until the password is replaced |
| Add a service | none | optional, links to the catalog |

Then a progress view, then a result: *installed, reachable at `http://<ip>:8770`, sign in with the
default password and change it*. A button opens the browser.

**Manage**, shown when `is_installed` is true. Three buttons, and nothing runs silently:

Repair re-copies the binary, re-registers the task and re-adds the firewall rule.

Uninstall confirms first, then removes the task, the rule, the config and the state directory. It does
not delete the exe it is running from, which is both the requirement and the reason no `MoveFileEx`
scheduling, temp copy or reboot is needed.

Upgrade appears only when the running exe differs from the installed copy. It copies the new binary
over the stable path and restarts the task.

**Result**, one screen reused by all three, showing what changed and what to do next.

#### W3. Uninstall keeps the install media

Today `uninstall` deletes the state directory, which holds the stable copy of the binary. That is
correct and stays. What changes is that it **never touches the exe that invoked it**, which today it
also does not, but only because `install` deletes the copy rather than the original.

The rule to encode and test: after `uninstall`, `current_exe()` still exists and still runs. The
existing message that names a binary outside the state directory becomes the normal case on Windows
rather than a footnote.

Consequence to state plainly in the wizard: the user can uninstall from the same file they installed
from, and install again from it later.

#### W4. The CLI must not regress

The risk in this version is not the wizard; it is that adding a GUI breaks the command line. So:

- Every existing subcommand gets a smoke test that runs it and checks the exit code.
- A test asserts that a non-Windows build has **no** egui in its dependency tree.
- A test asserts that arguments which look like a command never open a window.
- `--no-install` keeps meaning what it means today: run once, persist nothing.

#### W5. Size and startup

egui pulls in a windowing stack and a GL renderer. Two things to hold down:

Keep the feature list short: `default-features = false` with only `default_fonts` and `glow`. That
leaves out wgpu, the accessibility layer and native file dialogs. The 5.9 MB figure above is with
this configuration.

The wizard should appear in well under a second on the Surface. When it does not, the cause is almost
always font loading, so embed a single font with `include_bytes!` rather than the default set.

If the size turns out unacceptable, the fallback is the same wizard in a webview: ship the exe as it
is today and open a local page in the user's browser. That loses the single-artifact feel and is
recorded here so it is not re-argued from scratch.

---

#### Tests

| Test | Pins |
|---|---|
| `the_wizard_never_runs_when_an_argument_is_given` | CLI precedence over GUI |
| `uninstall_leaves_the_running_exe_in_place` | the requirement, asserted against a temp copy |
| `repair_is_idempotent` | two repairs leave one task and one binary |
| `upgrade_is_offered_only_when_the_binary_differs` | version comparison logic |
| `a_non_windows_build_has_no_gui_dependency` | the Unix binary is unchanged |

The GUI itself cannot be unit-tested honestly. It gets a manual sheet: install, manage, repair,
uninstall, then install again from the same file.

---

#### Order of work

1. W3 and W4 first: the uninstall rule and the CLI smoke tests, both without any GUI. They are the
   parts most likely to be got wrong, and they can land before egui is introduced.
2. The entry-point split with a placeholder window, so the dispatch is proven before the UI exists.
3. W1's console reattachment and the report sink.
4. W2's three screens.
5. W5 feature diet and startup measurement on the Surface.
6. Manual sheet, then release.

---

#### Deliberately not doing

- A separate installer executable, an `.msi`, or an Add/Remove Programs entry. One file was the
  requirement; a second artifact would be the thing we are avoiding.
- Code signing. Noted as a known friction, not a task.
- A GUI on Linux or macOS. egui would make it possible, and it is not wanted yet.
- Self-deletion tricks for the running exe. Removing the requirement removed the problem.
- A service account, elevation, or anything that changes the per-user decision already made.

---

## Windows test sheet

Everything here happens on the **Surface**. The Mac is only needed for a couple of checks and is
named where it matters. Work top to bottom: each step says what you should see, so a step that looks
fine but printed the wrong thing is a failure, not a pass.

Some commands need an **Administrator PowerShell**, marked as such. Everything else runs as you.

---

#### Step 0. Get the binary onto the Surface

On the **Mac**, the exe is built at:

```
/Volumes/SSD/workspace/github/observer-frog/rust/target/x86_64-pc-windows-gnu/release/observer-frog.exe
```

Copy it over the network (from the Mac):

```bash
scp -i ~/.ssh/windows-box \
  /Volumes/SSD/workspace/github/observer-frog/rust/target/x86_64-pc-windows-gnu/release/observer-frog.exe \
  user@192.0.2.10:C:/Users/you/observer-frog.exe
```

The username is whatever Windows made from the account, and a Microsoft account often truncates it
to five characters. Check `$env:USERNAME` rather than assuming it matches your name.

**Expected:** the file is about 4.6 MB.

---

#### Step 1. First run, no install

On the Surface, in a normal PowerShell:

```powershell
C:\Users\you\observer-frog.exe --version
C:\Users\you\observer-frog.exe
```

**Expected:**
- `--version` prints the version you downloaded
- The second command prints a short block: `serving http://127.0.0.1:8770/`, the machine's own
  hostname, `0 service(s), poll every 30s`, and the database path ending in
  `AppData\Local\observer-frog\status.db`
- It also warns that you are still on the default password. That is correct at this stage.

Leave it running and open `http://127.0.0.1:8770/` in a browser on the Surface.

**Expected:** the dashboard loads and shows CPU, memory, disk and uptime. You will be asked to sign in
and change the password; do that now and remember it.

Stop it with `Ctrl+C` before the next step.

---

#### Step 2. Install

```powershell
C:\Users\you\observer-frog.exe install
```

**Expected output, roughly:**

```
wrote a default config to C:\Users\you\AppData\Roaming\observer-frog\config.toml
installed as C:\Users\you\AppData\Roaming\observer-frog\observer-frog.task (head)
  binary C:\Users\you\AppData\Roaming\observer-frog\observer-frog.exe
  config C:\Users\you\AppData\Roaming\observer-frog\config.toml
```

and no `cannot register the scheduled task` line, and no firewall warning.

**Check what it actually did:**

```powershell
schtasks /Query /TN "observer-frog" /FO LIST
Get-NetFirewallRule -DisplayName "observer-frog" | Select DisplayName,Enabled,Profile
Get-NetTCPConnection -State Listen -LocalPort 8770
```

**Expected:**
- the task exists and its **Status is `Running`**
- the firewall rule exists with **Profile = `Any`** (not `Private`)
- port 8770 is listening on `0.0.0.0` or `::`

> If the firewall profile reads `Private`, the dashboard will not be reachable from other machines and
> everything else will look fine. That exact mistake cost a whole diagnosis during development.

---

#### Step 3. Reach it from the Mac

On the Mac:

```bash
curl -s --max-time 8 http://192.0.2.10:8770/api/health
```

**Expected:** `{"ok":true,"uptime_s":...}` with HTTP 200.

Then open `http://192.0.2.10:8770/` in the Mac's browser and sign in with the password from step 1.

**Expected:** the Surface's dashboard, showing the Surface's own CPU, memory and disk.

---

#### Step 4. Add a service so a probe actually runs

In the dashboard: **Settings**, under **Services**, and add **Syncthing** if it is not installed, or any service
you actually run on that machine.

**Expected:** the card appears and its state is either `up` or `down` with a real reason. A card stuck
at `down` with "not running" for something that *is* running is a probe failure. Note it.

Also check the services dropdown: **`hermes-desktop`, `v2raya`, `docker` and `wireguard` should not be
offered on Windows.** That is the per-platform catalog working.

---

#### Step 5. Sign out and back in

This is the test the development spike could not do.

1. Sign out of Windows (Start, your avatar, then Sign out).
2. Sign back in.
3. Wait about 30 seconds after the desktop appears, then on the Mac:

```bash
curl -s --max-time 8 http://192.0.2.10:8770/api/health
```

**Expected:** 200 again, without you running anything.

**If it is not listening**, the logon trigger is not firing. Report that. It is the single most
important unknown in the whole port.

---

#### Step 6. Reboot

Restart the Surface properly, sign in, wait a minute, then from the Mac:

```bash
curl -s --max-time 8 http://192.0.2.10:8770/api/health
```

**Expected:** 200 again.

This is the "install once, setup and forget" claim. If step 5 passed and step 6 failed, say so
separately, because they are different mechanisms.

---

#### Step 7. Pause, including indefinitely

In the dashboard, use the **Pause** dropdown next to the node name.

1. Choose **Until I resume**.
2. **Expected:** the label reads `Paused · indefinitely`, and it still says that after a page refresh.
3. Wait two or three minutes. **Expected:** it does not revert on its own.
4. Choose **Resume now**. **Expected:** the label goes back to `Pause`.

Also try **15 minutes** once, to confirm the timed pause still works and shows a countdown.

---

#### Step 8. Tail mode: Surface reports to the Debian head

This tests pairing, enrolment and reporting, which is most of what the product does.

1. On the Surface dashboard: **Settings**, under **This Node**, and set it to tail mode, pointing at your head.
   The head's dashboard address is `https://192.0.2.1:8770` and its report port is `8771`.
2. **Settings**, then **Pairing**, then **Scan**. **Expected:** the head appears in the list with a **Pair** button.
3. Click **Pair**. The button should change to `pairing…` and then something final. Nothing is a
   credential until you approve it.
4. On the **head** (the Debian laptop dashboard), open **Settings**, then **Pairing**. **Expected:** a pending
   request from the Surface with a tick and a cross. Click the **tick**.
5. Back on the Surface, wait up to a minute, then check the head's dashboard.

**Expected:** the Surface appears as a node with your chosen display name, and its services show real
states.

**Record:** the exact text of the pairing button after clicking it, and whether the head listed the
request. This is the area where a Windows-only bug is most likely.

---

#### Step 9. Head mode: Surface collects on its own

1. On the Surface: **Settings**, under **This Node**, set it to **head** (serving on, no head paired).
2. Restart the service so the change is clean:

```powershell
schtasks /End /TN "observer-frog"
schtasks /Run /TN "observer-frog"
Start-Sleep 5
```

3. From the Mac, open the Surface dashboard and confirm the node list shows only the Surface.
4. If you want to test receiving from another machine, point one of your Unix tails at the Surface's
   address and pair it the other way round.

**Expected:** the dashboard works as a head, and its own services keep updating.

---

#### Step 10. Uninstall, then uninstall again

```powershell
C:\Users\you\AppData\Roaming\observer-frog\observer-frog.exe uninstall
```

**Expected output:** `removed scheduled task observer-frog`, `autostart is off`, and a line naming each
directory it removed.

**Verify:**

```powershell
schtasks /Query /TN "observer-frog"
Get-NetFirewallRule -DisplayName "observer-frog"
Test-Path C:\Users\you\AppData\Roaming\observer-frog
Test-Path C:\Users\you\AppData\Local\observer-frog
```

**Expected:** the first two error with "cannot find", and both paths report `False`.

Run the same uninstall a **second time**.

**Expected:** it does not crash, and says there was nothing to remove. Uninstall must be safe to repeat.

---

#### Step 11. Reinstall and keep the data

Reinstall (step 2), change something you would notice (add a service), then:

```powershell
C:\Users\you\AppData\Roaming\observer-frog\observer-frog.exe uninstall --keep-data
```

**Expected:** the task and the firewall rule are gone, but the config and database survive. Verify:

```powershell
Test-Path C:\Users\you\AppData\Roaming\observer-frog\config.toml
Test-Path C:\Users\you\AppData\Local\observer-frog\status.db
```

**Expected:** both `True`.

Reinstall again and confirm the service you added in step 4 is still there.

---

#### Step 12. The job-monitor recipe

Optional, but it proves the `.bat` route documented for Windows.

1. Create `C:\Users\you\beat.bat`:

```bat
@echo off
curl -s -X POST http://127.0.0.1:8771/api/beat/probe
```

2. In the dashboard, add a custom **push monitor** with the id `probe` and a window of a few minutes.
3. Run the `.bat` by hand.
4. **Expected:** the card goes `up` with the beat count.

Nothing further needed. Task Scheduler integration is deliberately not part of the product.

---

#### What to send me

For each step, just say **pass** or **fail**, and for anything that fails paste:

1. the command you ran,
2. the exact output, including any PowerShell error,
3. what you expected.

Priority order if you run short of time: **step 2** (install), **step 5** (sign-out), **step 6**
(reboot), **step 8** (pairing as tail). Those four are where the real risk is. Steps 9 to 12 are
confirmations of behaviour that is already known to work on the other platforms.

---

#### Things that are expected, not bugs

- **SmartScreen warns on the .exe.** It is unsigned. Click More info, then Run anyway.
- **Nothing is reachable until you sign in**, because the task is a logon task. This is a decision, not
  a defect: pause the node on the head rather than expecting silence.
- **The default password warning** on first run, until you change it.
- **`hermes-desktop`, `docker`, `wireguard`, `v2raya` missing from the Windows dropdown.** Correct by
  design; their match strings are not Windows ones.

---

## How this was built

The code was written by AI agents running Hermes Agent, under my direction. I did not type it, and I
am not going to imply otherwise.

What I did was the part that decides whether the result is any good. I set the constraints: native
install only, no container, one binary with independent `serve` and `report_to` settings instead of a
mode switch, a catalog of known services instead of a free-form probe builder. I chose what to leave
out, which was most of it. I read the diffs, ran it against my own machines, and reported what broke.

The tests were written by the AI as well, which is worth knowing when you weigh them: they encode the
same understanding that produced the code. Read the code before you trust it with anything that
matters, expect rough edges, and treat support as best-effort. The licence says the software comes
with no warranty, and in this case that is not boilerplate.
---
## Honest limits

Maintained around other work, so issues may sit for a while. GPU utilisation is not available on macOS
without root, and temperatures need elevation on Windows and lie on some desktops; both report as
unavailable rather than inventing a number. Process matching is name-based and will occasionally
surprise you. The catalog is a curated list, not a discovery engine.

It began in Python. That original is frozen on the `python-v0.1` branch and is no longer part of this
tree. Rust replaced it for distribution: 2.6 MB against 48 MB for a single-file Python executable that
antivirus software flags. Memory is 8 MB against 40, and the frozen branch is kept as the parity
reference.

The port was verified against that branch by a harness that lives outside this repository, because its
golden payloads contain host-specific topology. It compared both builds on the same configuration:
every endpoint, every service state, every response shape, byte-identical web assets, and a 0.55% pixel
difference on rendered screenshots, from volatile CPU and latency only.

Every timestamp in the payload and the database is an absolute epoch second, never a local-naive string
and never milliseconds, so durations subtract directly.
