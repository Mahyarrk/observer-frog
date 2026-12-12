# observer-frog

I run services across three machines and got tired of checking on them. SSH, then
`systemctl status`, then trying to remember which port belongs to what. I wanted one page I could
open from my phone, so I wrote this.

It watches the services you list, records when they go down and come back, keeps 30 days of uptime,
and serves a web app you can install on your home screen. Installed, it sends notifications while the
app is closed. One static binary, no runtime, about 8 MB resident, on macOS, Linux and Windows.

It is not Uptime Kuma. Kuma monitors any URL, knows ninety notification services, and has 95,000
stars for good reason. This exists because I wanted a single binary on machines where Docker is not an
option, and because "is my Syncthing still Syncthing" is a narrower question than "does this URL
answer". If the narrow question is yours, this is one file to install.

## What it does

Each service is checked by whichever probe fits it: HTTP with a signature phrase, a TCP connect, a
host process, a file's age or a field inside a JSON file, or a pushed heartbeat from a job that has no
port. A service can also name a network interface, which is how a kernel-side WireGuard tunnel is
seen. I care more about proving the thing is what it claims to be than about a port answering, so an
HTTP check can ask for a phrase in the body and a status code you pick.

30 common self-hosted things are known by name, so adding Syncthing or Vaultwarden is one command and
the right port and signature are already filled in. Anything else can be written by hand, including
scheduled jobs with no port at all, which report in and go stale when they stop.

The dashboard shows CPU, memory, disk and uptime for the host, a card per service with latency and
resident memory, and a 7-day uptime strip per service where a missing hour is grey rather than absent.

Alerts go out over ntfy, a webhook, Telegram, or push to an installed phone. A service that fails is
reported once, not once per check. A burst of failures arrives as one message naming the machine and
the time. A whole machine going quiet is its own alert, because silence and failure are different
things and the dashboard says which one you have.

Alerts pause per machine, for fifteen minutes, an hour, or until you turn them back on. The probes
keep running while they are paused, so the uptime strip still knows what happened in the hours nobody
was being told. Quiet hours are the same idea against a clock, mostly so a job that exits at three in
the morning stops waking me up. Disk thresholds and certificate expiry are off until you set them, and
they speak once when the line is crossed rather than once per check.

Containers come in through Portainer, when there is one on the machine, because this runs as your own
user and Docker's socket belongs to root. The Portainer card counts what is up, every container gets a
row, and stop or restart asks for the dashboard password again before it touches anything. Only pinned
containers get buttons, so a stray tap cannot reach one I did not choose.

`observer-frog doctor` covers what I used to check by hand: which process holds each port, whether the
unit is alive, whether the database opens, and how long the certificate has left.

Backup is one `.tar` holding the config, the database, the TLS pair and the push key. It is manual on
purpose: that file contains your password hash and three private keys, so it is treated like a
password and never written on a schedule.

## Install

Download the file for your platform from [releases](https://github.com/Mahyarrk/observer-frog/releases):

| Platform | File |
|---|---|
| Linux x86-64 | `of-linux-x86_64` |
| macOS on Apple silicon | `of-macos-arm64` |
| Windows x86-64 | `of-windows-x86_64.exe` |

Run it once. That writes a default config and serves the dashboard with your host metrics already on
screen:

```bash
chmod +x of-linux-x86_64
mkdir -p ~/.local/bin
mv of-linux-x86_64 ~/.local/bin/observer-frog
~/.local/bin/observer-frog
```

That single run is the whole setup. It writes a default config, listens on **every interface** so
your phone and your other machines can reach it, and **installs itself to start on its own**: a
launch agent on macOS, a user unit on Linux, a logon task on Windows. There is no second command to
remember.

On Windows the installed service starts silently at logon and puts a frog in the notification area.
Right-click it for Exit. Running the exe with no arguments opens an installer, which offers Repair,
Upgrade and Uninstall once something is installed.

On Linux, one extra step so it starts before anyone logs in:

```bash
loginctl enable-linger $USER
```

It starts with no services, which is a working install: host metrics appear immediately and you add
what you want from the dashboard.

The dashboard stays shut until you replace the default password, so binding wide is not an open door.
If you would rather keep it on one machine, set `bind = "127.0.0.1"` in the config. Push
notifications need HTTPS as well, and [the documentation](docs/DOCUMENTATION.md#push-on-a-phone)
covers that.

A run you do not want to persist takes `--no-install`:

```bash
observer-frog --no-install
```

Building from source is `git clone`, then `cargo build --release` in `rust/`. First build takes a few
minutes because SQLite compiles from source.

## Uninstall

```bash
observer-frog uninstall
```

Removes autostart, the binary at the stable path, the state directory holding the database and keys,
and the config file. Running it where nothing is installed is not an error, so it is safe to run
twice.

If you plan to reinstall and want your history back, keep the data:

```bash
observer-frog uninstall --keep-data
```

That leaves the database and config in place and still removes autostart and the binary.

A copy of the binary you put somewhere yourself, such as `~/.local/bin/observer-frog`, is not deleted.
The output names the path so you can remove it.

## Update

`install` after replacing the binary is the whole update. It copies to the stable path and restarts.

```bash
mv observer-frog-<platform> ~/.local/bin/observer-frog.new
chmod +x ~/.local/bin/observer-frog.new
mv -f ~/.local/bin/observer-frog.new ~/.local/bin/observer-frog
observer-frog install
```

Never copy over a binary that is currently running. Write `.new` and rename, which is what `install`
does for you.

An update never changes a setting. New options ship with a default that reproduces what you had, and
values you set are left alone.

## Backup

The **Backup** tab in Settings writes one `.tar` with the config, the database, the TLS pair and the push key,
and reads one back. Restoring refuses an archive without a database, or one from a newer schema, and
copies the current database aside before writing anything.

Losing the push key invalidates every subscribed phone, so this file is worth having before you need
it.

## More

The full manual is [docs/DOCUMENTATION.md](docs/DOCUMENTATION.md): probe types, the config file,
pairing, the certificate recipe, every endpoint, and what I learned testing against a live install the
hard way.

## Google Drive needs your own OAuth client

Drive is an API, and Google only gives API access to an application with a client id. This program
ships without one. An earlier build borrowed rclone's published client, which put rclone's name on my
consent screen and left the whole feature at the mercy of their rate limits until they retired it, so
that is gone.

You supply the client. Make a project at console.cloud.google.com, turn on the Drive API, create an
OAuth client of type **Desktop app**, and paste the id and secret into the Backup tab. Five minutes,
once, and the sign-in screen is yours after that.

The upload code itself is [rclone-gdrive-rust](https://github.com/Mahyarrk/rclone-gdrive-rust), a
small crate with no async runtime that does the four calls a backup needs.

## How this was built

The code was written by AI agents running Hermes Agent, under my direction. I did not type it, and I
am not going to imply otherwise.

What I actually did was decide the shape: no container, native install, one binary that can serve and
report at the same time instead of a mode switch, and a fixed catalog instead of a probe builder that
lets you shoot yourself in the foot. I cut most of what the first drafts wanted. Then I ran it on my
own machines and kept reporting what broke, which took longer than writing the first version.

The tests were written by the AI too, so they encode the same understanding that produced the code.
Read the code before you trust it with anything that matters, and treat support as best-effort. The
licence says no warranty, and here that is not boilerplate.

## Licence

MIT.
