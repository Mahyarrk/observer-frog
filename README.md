# observer-frog

I run a handful of services across three machines: a Mac that does the work, a small Debian box that
holds the pieces I do not want to babysit, and an Ubuntu server. Checking on them meant SSH, then
`systemctl status`, then remembering which port belongs to what. I wanted one page I could look at
from my phone, so I wrote this.

It watches the services you list, records when they go down and come back, keeps 30 days of uptime,
and serves a web app you can install on your home screen. Once installed it receives notifications
while the app is closed, which is the one thing a dashboard you have to open cannot do. One static
binary, no runtime, around 8 MB resident.

## Install

Download the binary for your platform from [releases](https://github.com/Mahyarrk/observer-frog/releases),
then run it once to write a default config:

```bash
# Linux x86-64 (statically linked, no glibc needed)
chmod +x of-linux-x86_64
mkdir -p ~/.local/bin
mv of-linux-x86_64 ~/.local/bin/observer-frog
~/.local/bin/observer-frog
```

That serves `http://127.0.0.1:8770/` with CPU, memory, disk and uptime already on screen. You start
with no services, which is a working install.

Then have it come back on its own:

```bash
observer-frog install
```

On Linux that writes a user unit, so also allow it to start before anyone logs in:

```bash
loginctl enable-linger $USER
```

No root and no container. To build from source instead:

```bash
git clone https://github.com/Mahyarrk/observer-frog.git
cd observer-frog/rust && cargo build --release
./target/release/observer-frog
```

## Update

`install` after replacing the binary **is** the whole update: it copies to the stable path and
restarts.

```bash
mv observer-frog-<platform> ~/.local/bin/observer-frog.new
chmod +x ~/.local/bin/observer-frog.new
mv -f ~/.local/bin/observer-frog.new ~/.local/bin/observer-frog
observer-frog install
```

From source, `git pull`, `cargo build --release`, then `./target/release/observer-frog install`.
Never copy over a running binary: write `.new` and rename, which is what `install` does for you.

An update never changes a setting. New options ship with a default that reproduces what you had, and
values you set are left alone.

## Uninstall

```bash
observer-frog uninstall
```

That removes autostart, the binary, and everything the tool stored: the state directory with the
database and keys, and the config file. Safe to run twice.

To keep your history for a later reinstall, keep the data:

```bash
observer-frog uninstall --keep-data
```

A copy of the binary you put somewhere yourself, such as `~/.local/bin/observer-frog`, is not deleted;
the output names the path.

## Two machines

Any copy can be a head or a tail, and it is a setting rather than a separate install. A head collects
from the others, a tail reports to one, and the switch takes effect without a restart.

```toml
[serve]
enabled = true       # this machine collects
report_to = ""       # empty: it sends nothing anywhere
```

Pairing happens in Settings: scan the LAN, pick the head, and approve it there with a tick. Nothing is
trusted until you click, and only the token's digest is stored, so a stolen database hands nobody a
working credential.

## Notifications

Routes live in Settings: ntfy, a webhook, Telegram, and push to an installed phone.

Push is the one that reaches you away from home, since the others are LAN-scoped, so the two are
complementary rather than alternatives. Push needs HTTPS with a certificate the phone trusts, and on
iOS it only works from a Home Screen install, never from a Safari tab. What push cannot do is report
the head being down, because a push is sent by the head. Keep one of the other routes on for that.

## Backup

Settings → **Backup** writes one `.tar` holding the config, the database, the TLS pair and the push
key, and reads one back. It is manual by design: the file contains the password hash, the session
secret and three private keys, so it is treated as a password. Never written on a schedule, never sent
anywhere.

## Adding a service

There is a catalog of 23 common self-hosted things, or you can write a probe by hand.

```bash
observer-frog catalog              # what is available
observer-frog add syncthing        # prints a config block
observer-frog discover             # what is running on this machine right now
```

The same actions are behind the gear icon, in the Services tab, with port overrides and removal. An
add probes the service before writing it, so you cannot end up watching a port nobody is listening on.

## More

Everything else is in **[docs/DOCUMENTATION.md](docs/DOCUMENTATION.md)**: probe types, the config
format, pairing internals, the certificate recipe, every endpoint, the design rules and the invariants,
the code map, and how to test against a live install without damaging it.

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

## Licence

MIT.
