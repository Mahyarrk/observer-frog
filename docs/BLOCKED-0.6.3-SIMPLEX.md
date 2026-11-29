# SimpleX works — through a SOCKS proxy, not directly

**Verdict: usable.** The direct path is blocked on this network; through a SOCKS5 proxy the bot
created a real address. 0.6.3 is buildable.

## The shortest version

`simplex-chat` needs a SOCKS5 proxy that offers **username/password** authentication. Direct SMP
connections are dropped by this network. Point it at such a proxy and it works:

```bash
simplex-chat -d <dir> -p 5225 --socks-proxy 127.0.0.1:<port> -s "smp://<key>@smp4.simplex.im"
```

## Two ports that get confused

| Port | Whose | Changeable |
|---|---|---|
| `-p/--chat-server-port` | ours — the local WebSocket the observer talks to | yes, our flag |
| `5223` on `smp*.simplex.im` | the relay's own listening port | no — not ours to change |

`--smp-web-port` moves relays to 443 for networks that block 5223. Not needed once a proxy is in play.

## Why an ordinary proxy will not do

A proxy offering **method 0 (no auth) only** fails outright:

```
connectError: "cannot connect with no socks method of authentication
  at Network/Socks5.hs:87:44 in socks-0.6.1"
```

SimpleX does not use SOCKS auth as a login. It sends a **random per-connection value as an isolation
key**, with an empty password — observed on the wire:

```
auth attempt user=b'XMA24QVjFTYT+u3XfWs1M17gXa+aTWBLKh/jDgYv6Jo=' pass=b''
```

So the proxy must offer method 2 and accept *any* credentials. One that validates logins strictly is
not required; one that ignores them is what SimpleX expects.

## What was established along the way

Six relays (smp4/6/8/11/12/14), both ports, from two machines on different uplinks:

- TCP and TLS always succeed, reaching the genuine `CN=SMP server CA, O=SimpleX`
- The SMP server handshake always arrives — 16384 bytes, complete 1936-byte content block
- Commands sent directly afterwards get no reply to a handshake-only test client — **expected, and it
  proves nothing**: unsigned transmissions are discarded by design without an AUTH key
- The official CLI v7.1.5 (the current release) connects, logs `NEW`, then reports `BROKER TIMEOUT`
- Through a SOCKS5 that accepts auth, the **same CLI creates an address successfully**

## Why the direct failure is the network and not the client

`simplexmq`'s `Server.hs` handles `NEW` directly by `processCommand` — no concurrency slot, no
server-side wait:

```haskell
Cmd SCreator (NEW nqr@NewQueueReq {auth_}) ->
  response <$> ifM allowNew (createQueue nqr) (pure (corrId, entId, ERR AUTH))
```

A server that received `NEW` would answer `OK`, `ERR AUTH` or `ERR SYNTAX`. Silence means the
connection never carried it — consistent with the network dropping direct SMP, and with a proxy
fixing it. The `forkCmd`/`maxClientCmdWait` timeout is for proxied commands and name resolution, not
this path.

## Removing the onion from the broker

Pass the server key with the clearnet hostname only:

```
-s "smp://<server-key>@smp4.simplex.im"
```

Confirmed: the resulting `brokerAddress` carries no `.onion`. The onion comes from the server's own
published address document, not from a flag.

## Two decisions that are settled

- **The observer owns the bot instance** — it creates the database in its own state directory and
  supervises `simplex-chat` as a child, with attach-only as the escape hatch. A personal SimpleX
  client can never serve: it would send as the user, share history with private messages, and SQLite
  takes one writer.
- **The user installs the binary** (option 1). The observer detects it on `PATH` and refuses with the
  exact command rather than downloading and executing an 87 MB Haskell binary itself.

## Consequence for the build

The observer must be able to pass `--socks-proxy`, so this sink needs a proxy setting the others do
not have. That is a real difference from ntfy, webhook and telegram — all of which are plain HTTP
POSTs — and it is the one thing this version adds to the config schema.
