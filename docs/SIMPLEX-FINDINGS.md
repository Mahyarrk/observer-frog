# SimpleX route: what is true, and what I got wrong getting here

The route ships in 0.6.3. This file records the findings that shaped the code, **including two
conclusions I recorded here earlier that were wrong**, because a future reader re-deriving this would
otherwise repeat them.

## What the code does

The observer supervises its own `simplex-chat` child, publishes a bot address, and delivers alerts to
an operator-approved contact. It rotates relays, and it can bridge a SOCKS proxy.

```
simplex-chat -d <state>/simplex/try-<relay>/bot -p 5225 \
  --create-bot-display-name "Observer Frog" \
  -s "smp://<relay-key>@smpN.simplex.im"
```

## The two ports, which are constantly confused

| Port | Whose | Ours to change? |
|---|---|---|
| `-p/--chat-server-port` | ours: the local WebSocket the observer drives | yes |
| `5223` on `smp*.simplex.im` | the relay's own SMP listener | **no** |

5225 is what we pass for `-p`. It is **not** the CLI's default: with no `-p` the CLI picks a random
free port, which is why every launch passes it explicitly.

## The relay must be named, and more than one must be available

The CLI carries a **preset relay list compiled into the binary** (`PresetServers {operators = …}`),
and that list includes `.onion` addresses. An onion relay is unreachable without Tor, so a bot left to
its defaults can fail on a network that reaches everything else fine.

So `-s` names a clearnet relay — and the observer tries several, because a relay is somebody else's
server and they are not equally healthy. Measured back to back, same machine, minutes apart:

| Relay | Result |
|---|---|
| smp9 | published an address |
| smp8 | published an address |
| smp4 | `timeoutError` |
| smp16 | `timeoutError` |

One hardcoded relay means one unwell server takes the notification channel down.

## Each relay attempt needs its own profile directory

Reusing one profile across relays makes the CLI die instantly on startup:

```
SQLite3 ErrorConstraint: UNIQUE constraint failed:
  protocol_servers.user_id, protocol_servers.host, protocol_servers.port
```

A profile binds the relay it published through; passing a different `-s` on the same profile inserts a
duplicate server row. Each attempt therefore gets `try-<relay>/`, and the winner is promoted to `bot/`
so a restart resumes a profile known to work.

## The SOCKS bridge, and why it exists

`simplex-chat`'s bundled SOCKS client refuses a proxy that offers **no-auth only**:

```
connectError: "cannot connect with no socks method of authentication
  at Network/Socks5.hs:87 in socks-0.6.1"
```

Most proxies people run offer nothing else — Xray answers `0xFF` when asked for username/password
alone. SimpleX without credentials fails the other way: it will not connect at all without an auth
negotiation.

`src/socks_shim.rs` bridges that gap. It listens on `127.0.0.1` only, accepts the method-2 handshake
SimpleX insists on, and forwards to the operator's real proxy using whichever method *that* proxy
speaks. It exists only while a SimpleX route is ticked and forwards only to the configured endpoint.

SimpleX does not use SOCKS auth as a login: it sends a **random per-connection value** as an isolation
key, with an empty password. Observed on the wire:

```
auth user=b'XMA24QVjFTYT+u3XfWs1M17gXa+aTWBLKh/jDgYv6Jo=' pass=b''
```

So the bridge must accept *any* credentials. One that validates logins strictly is not required.

## CORRECTION: `--smp-web-port-servers off` is wrong through a proxy

An earlier version of this file claimed 5223 must be forced and that 443 was mangled. **That was
backwards**, and the flag was removed.

| Configuration | Port used | Result |
|---|---|---|
| proxy + default | **443** | **published** |
| proxy + `--smp-web-port-servers off` | 5223 | failed |
| direct, no proxy | 5223 | published |

Through a proxy, 443 works. Direct, 5223 works. The flag generalised from one `Error_EOF` observation
and then caused several later investigations to chase a fault I had introduced. The code now
deliberately does **not** set it.

## CORRECTION: a raw PING probe proves nothing

An earlier investigation concluded that "outbound commands are dropped by the network" because a
hand-written client got no reply to a `PING` after completing the SMP handshake. **That inference was
invalid**: unsigned transmissions are discarded by the server by design, so silence was the expected
answer, not evidence.

What actually distinguishes the cases is the CLI's own log, which shows it connecting, sending `NEW`,
and receiving a server-generated error — not a network silence.

## The address is nested

`connLinkContact` is an **object**, not a string:

```json
{"resp": {"type": "userContactLinkCreated",
          "connLinkContact": {"connFullLink": "simplex:/contact#/…",
                              "connShortLink": "https://smpN.simplex.im/a#…"}}}
```

An extractor that only accepted strings reported successful creations as failures.

## API commands used

Taken from the CLI's published bot API (`bots/api/COMMANDS.md`), not guessed:

```
/user                     → activeUser, userId
/_show_address <userId>   → userContactLink
/_address <userId>        → creates and publishes
/_contacts <userId>       → contactsList
/_accept <reqId>          → accept a contact request
/_send @<chatId> json [{msgContent:{type:"text",text:…}}]
```

## Two decisions that are settled

- **The observer owns the bot instance.** A user's personal SimpleX client can never serve: it would
  send as them, share a database with their private messages, and SQLite takes one writer.
- **The operator installs the binary.** The observer detects `simplex-chat` on `PATH` and refuses with
  a clear message rather than downloading and executing an 87 MB third-party binary itself.

## Still unproven

`/_send` has been verified against the documented shape but has **never delivered a message to a live
peer**, because that requires an operator-approved contact. Treat delivery as inferred, not
demonstrated, until a real alert arrives.
