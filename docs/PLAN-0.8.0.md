# 0.8.0: Windows

The first port that is not Unix. Everything below is scoped to make the existing product run on
Windows, not to add to it. Same binary, same dashboard, same five probe types, same five ways of being
notified, same install/uninstall contract. Where Windows has no equivalent for something, the answer is
"document the workaround", not "build a new feature".

Two versions after this one are already named, and both constrain the design here: 0.8.1 adds a
Portainer API connection, 0.8.2 adds Google Drive for backup uploads. Neither is built now, but two
decisions in this plan exist to keep them cheap later. They are called out where they appear.

---

## Status

| Package | State |
|---|---|
| W1 platform field | **done** — field, filter, 4 entries tagged, 3 tests |
| W2 install / is_installed / uninstall | **code complete, untested on hardware** |
| W3 host metrics | done in the spike (`sysinfo::Disks`) |
| W4 probes | need the Surface: docker and wireguard entries |
| W5 indefinite pause | **done** — `-1` sentinel, 2 tests |
| W6 documentation | **done** — install, uninstall, `.bat` recipe, unsigned warning |
| Hardware test sheet | [TESTING-WINDOWS.md](TESTING-WINDOWS.md) — 12 steps, run before release |

## Done when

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

## What is already true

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

## Decisions taken, with the reasoning that will not be re-argued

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

## W1. Platform field on catalog entries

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

## W2. Install, is_installed, uninstall

`rust/src/install.rs` returns `"autostart is not implemented on {os}"` from three places: `unit_path`,
`render`, and the service-definition wrapper around them. `install`, `is_installed` and `uninstall`
already exist and dispatch by platform, so Windows joins them. Verified by grepping the source, not from
memory.

### install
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

### is_installed
Query the scheduler **and** probe the port. A task that exists but whose process is dead is not
installed, and a process running from a hand-started exe is not installed either. The Settings
checkbox reads this, and it previously snapped back to "on" after every refresh because it was reading
a file's existence.

### uninstall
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

## W3. Host metrics

`metrics.rs` already has three `disk_usage` implementations after the spike, and `sysinfo` supplies
CPU, memory, uptime and the network counters. Nothing to add.

Explicitly **not** added: battery level, GPU, temperatures. The other two platforms do not report them
and this port does not get new features. The existing honest-null behaviour covers the gap.

## W4. Probes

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

## W5. Pause gets an indefinite option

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

## W6. Documentation

- Install and uninstall sections for Windows, in the same wiki shape as the others.
- The `.bat` recipe for a scheduled job that reports in, next to the cron recipe.
- An honest note that a logon task stops when the machine signs out, and that the operator should
  pause the node rather than expect silence.
- The release notes must say the binary is unsigned. Windows SmartScreen will warn on first run, and
  an explanation is better than a surprise.

---

## Tests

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

## Order of work

1. W1 platform field and the tags. Small, and it makes everything after it honest.
2. W5 pause sentinel. Independent of Windows, and needed before the first Windows tail reports.
3. W2 install/uninstall against the real machine, one function at a time, verified by hand each time.
4. W3 and W4 verified on hardware, with the docker and wireguard entries decided by evidence.
5. W6 documentation, last, so it describes what exists.
6. Release as 0.8.0 with a third binary, `of-windows-x86_64.exe`, named and documented like the others.
   The existing two are `of-linux-x86_64` and `of-macos-arm64`, and the install commands depend on
   those names, so the Windows one follows the same pattern.

---

## Deliberately not in this version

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

## Open, to settle with evidence on the Surface

1. Does the logon task start the service when the machine wakes from sleep without a re-login, or only
   after a real sign-in? This decides whether a sleeping tablet stops reporting.
2. Can a running `observer-frog.exe` uninstall itself on Windows, or does the binary have to be
   renamed before deletion? Determines the shape of W2's last step.
3. Which process name does Docker Desktop actually use on Windows, and does its entry deserve a
   Windows match string at all?
