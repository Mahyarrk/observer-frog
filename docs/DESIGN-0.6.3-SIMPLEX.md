# 0.6.3 SimpleX: decided design

Settled before any code, because the answers change the shape of everything below them.

## The constraint that decided it

**A user's personal SimpleX client can never be the bot.** Not a preference — three hard reasons:

1. It would send as them, into their real conversations.
2. The bot's history would share a database with their private messages.
3. SQLite takes one writer; two processes cannot share one chat database.

So a *second, dedicated instance* is mandatory. What was open is who creates and runs it.

## Decisions

### 1. The observer owns the bot instance

The observer creates the bot's database in its own state directory and spawns `simplex-chat` as a
supervised child. Settings shows **Create bot**; the address appears; the operator adds it from their
phone once.

Attach-only stays available: if a bot database and port are configured explicitly, the observer
connects to that and never spawns anything.

**Why not attach-only as the only path:** its failure mode is silence. Three manual steps (create a
profile, pick a port, write a unit) each fail quietly, and a route that looks configured while
delivering nothing is the precise bug class this notification layer exists to prevent.

### 2. The binary is the operator's to install

The observer **detects `simplex-chat` on PATH and refuses clearly if it is absent.** It does not
download it.

**Why not download it:** the observer fetching an 87 MB third-party binary and then executing it
makes the observer a supply-chain link, and that needs pinned per-platform checksums, an update
policy and a platform matrix — a subsystem to save one command. Built without checksums it is a
remote-code-execution path in a security-adjacent tool.

There is no distro package: `apt-cache policy simplex-chat` returns nothing on Debian 13 and
Ubuntu. The supported path is the GitHub release asset.

The preflight names the exact command for the platform, then records the version it found and shows
it in Settings, so an API change is visible rather than mysterious. No invented version floor.

### 3. The bot runs on the head

It covers service alerts, which is where every other sink already lives. Head-death notification
stays with Telegram and ntfy: a bot on the head dies with the head, so it cannot announce that death.

Tail-hosted SimpleX remains possible later if the operator wants it as the head-death channel.

### 4. Every connection is mediated by the operator

The GUI tick sends the SimpleX *accept* command to the CLI. The CLI does not auto-accept contacts —
and it cannot: v7.1.5 has `--auto-accept-files` but no contact equivalent.

The flow mirrors Telegram exactly:

1. **Create bot** → database, profile, address
2. the address is shown; the operator adds it from their phone, once (permanent address, not a
   one-time invite)
3. the contact request arrives
4. it appears in Settings as **pending**, like a machine asking to pair
5. **tick** → the observer sends the accept command → the contact is established
6. alerts flow to that contact

## Verified on the laptop before deciding

```
binary      /usr/local/bin/simplex-chat, v7.1.5.0, runs as `user`
headless    -d <db> --create-bot-display-name "Observer Frog" creates the profile non-interactively
listener    -p 5225 answers `HTTP/1.1 101 WebSocket Protocol Handshake`
first run   without the bot flag it prompts for a display name and exits on EOF
auto-accept no contact flag exists; only --auto-accept-files
```

## Settled during the build

The open questions at the end of the original design are answered:

```
port 5225   what the observer passes for -p. NOT the CLI's default: with no -p it picks a
            random free port, and 5223 is the relay's own SMP port, not ours.
relay       the CLI ships a preset list compiled into the binary, and it includes .onion
            addresses. -s must name a clearnet relay or the bot uses a relay it cannot reach.
rotation    smp9 and smp8 published addresses; smp4 and smp16 returned timeoutError, back to
            back on the same machine. The relay that worked in one run failed in the next,
            so the observer now tries each in turn and remembers the one that answered.
proxy       through a proxy the CLI uses relays on 443 and that WORKS (address published).
            Forcing 5223 with --smp-web-port-servers off fails; the flag is deliberately
            not set. Direct, without a proxy, 5223 is what works.
profile     each relay attempt needs its own profile: reusing one makes the CLI die on a
            duplicate protocol_servers row.
auto-accept confirmed: no contact flag exists; only --auto-accept-files.
address     /_address <userId> creates and publishes; /_show_address reads it back.
send        /_send @<chatId> json [{msgContent:{type:"text",text:...}}]
```

See [SIMPLEX-FINDINGS.md](SIMPLEX-FINDINGS.md) for the SOCKS proxy quirk, why a loopback bridge
exists, and two conclusions that were recorded and later corrected.
