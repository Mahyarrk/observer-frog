# observer-frog

I run a handful of services across three machines: a Mac that does the work, a small Debian box that
holds the pieces I do not want to babysit, and an Ubuntu server. Checking on them meant SSH, then
`systemctl status`, then remembering which port belongs to what. I wanted one page I could look at
from my phone, so I wrote this.

It watches the services you list, records when they go down and come back, keeps 30 days of uptime,
and serves a PWA you can install on your home screen. Once installed it receives **push
notifications while the app is closed** — the one thing a dashboard you have to open cannot do.
One static binary, no runtime, ~5-8 MB resident on Linux.

## Quick start

```bash
git clone https://github.com/Mahyarrk/observer-frog.git
cd observer-frog/rust
cargo build --release
./target/release/observer-frog
```

That serves `http://127.0.0.1:8770/`. No configuration is needed to get value out of it: CPU, memory,
disk and uptime appear immediately, and you start with zero services. The first run writes
`~/.config/observer-frog/config.toml` so there is something to edit, and so `install` has a file to
point the service at.

Reachable only from this machine by default. Settings → This Node → Network switches that to every
interface, or to one address you choose, which is what a phone installing the PWA needs.

To have it come back on its own:

```bash
observer-frog install     # LaunchAgent on macOS, user unit on Linux
```

## Two machines

Every copy runs the same code and keeps its own dashboard. Which one aggregates is a setting, not an
install profile, and it can be flipped from the dashboard without a restart.

```toml
[serve]
enabled = true       # this machine collects from the others
report_to = ""       # empty: it sends nothing anywhere
```

Set `enabled = false` and give `report_to` an address to make a machine report to another instead.
A machine with neither is idle, not broken: it still shows its own numbers.

Pairing happens in Settings, in the Pairing tab. Scan the LAN, pick the head, and the request goes
out; the head shows it with a tick and a cross, and nothing is trusted until you click. The token
travels one way and only its digest is stored, so a stolen database hands nobody a working
credential.

## Notifications that reach you

Routes live in Settings: ntfy, a webhook, Telegram, and push to an installed phone app. Push is the
one that reaches you away from home — the others are LAN-scoped — so the two are complementary rather
than alternatives. **Push cannot report the head being down**, because a push is sent by the head;
keep one of the others on for that.

Push needs HTTPS with a certificate the phone trusts, and on iOS it only works from a Home Screen
install, never from a Safari tab. Settings → Notifications → Push explains which case your device is
in, and offers instructions rather than a dead button when it cannot work.

`docs/GUIDE.md` has the install steps for both platforms, the certificate notes, and the fuller
account of what push can and cannot do.

## Backup and restore

Settings → **Backup** writes one `.tar` holding the config, the database, the TLS pair and the push
key, and reads one back. It is manual by design: the file contains the password hash, the session
secret and three private keys, so it is treated as a password — never written on a schedule, never
sent anywhere. A restore keeps the previous database as `status.db.pre-import` and asks for a
restart.

## Adding a service

There is a catalog of 22 common self-hosted things, or you can write a probe by hand.

```bash
observer-frog catalog              # what is available
observer-frog add syncthing        # prints a config block to paste
observer-frog discover             # what is running on this machine right now
```

The same actions are behind the gear icon in the header, in the Services tab, with custom ports
and removal. Adding one probes it before writing it, so you cannot end up watching a port nobody
is listening on, and the card appears straight after the add rather than after a reload.

## Notifications

The head can tell you when something goes down, through an ntfy server you run, a Telegram bot you
created with @BotFather, or any URL that takes a JSON POST. All three live in Settings, on the
Notifications tab, and share one shape: a tick, an address, and a test button that sends a real
message so you find out now rather than during an outage.

A service only tells you it is down once it has failed four polls in a row, which is roughly two
minutes at the default interval. That is deliberate: one slow probe is not an outage.

A machine that reports to a head also notices when that head stops answering, and says so once. That
is the one failure a head cannot report about itself.

If a proxy is the only way out of your network, Settings → Proxy sets one for the node and every
alert route uses it. Off by default, because an alert that travels through the tunnel it is watching
stays quiet during the outage you most wanted to hear about.

Thirty days of uptime and latency are drawn per service from an hourly rollup, with gaps drawn as
gaps rather than filled in.

Details and the config it writes: **[docs/GUIDE.md](docs/GUIDE.md#notifications)**.

## More

Setup, pairing, probe types, the config format, endpoints, and what it deliberately does not do:
**[docs/GUIDE.md](docs/GUIDE.md)**.

The rules behind the behaviour, and why each exists: [docs/DESIGN.md](docs/DESIGN.md).

Where it is going, and what it deliberately will not do: [docs/ROADMAP.md](docs/ROADMAP.md).

## How this was built, and by whom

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

## Licence

MIT.
