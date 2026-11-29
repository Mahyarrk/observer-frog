# SimpleX is blocked by the network, not by the code

SimpleX can't be built for now: on this network no SMP relay will process a single command. It is
worth writing down precisely, because the failure looks like a bug in our code and is not.

## What we can and cannot control

Two different ports get confused in this discussion, so, first:

| Port | Whose | Changeable |
|---|---|---|
| `-p/--chat-server-port` | ours — the local WebSocket the observer talks to | yes, our flag |
| `5223` on `smp*.simplex.im` | the relay's own listening port | no — not ours to change |

`--smp-web-port` exists for networks that block 5223. Here 5223 is fine, so it is not needed.

## The evidence

The CLI's own log, with a clearnet-only broker:

```
16:35:42  A (1) --> smp4.simplex.im : NEW
16:35:44  Agent connected to smp4.simplex.im (user 1)
16:35:51  A (1) <-- smp4.simplex.im : BROKER {brokerErr = TIMEOUT}
```

Established by direct test, on the laptop and again on the Mac (different uplink):

- TCP to six relays on 5223 — open
- TLS with SNI — reaches the genuine `CN=SMP server CA, O=SimpleX`
- SMP server handshake — **16384 bytes arrive, including a complete 1936-byte content block**
- A `PING` sent immediately afterwards — **no reply, ever. The socket stays open and nothing comes back**
- Same result on all six relays, and on port 443
- `--tcp-timeout 30`, a longer timeout, changed nothing
- `serviceCerts` / `--host-mode public` — same failure; onion is not involved
- The installed CLI v7.1.5.0 **is the current release**, so this is not version drift

So: everything the server says reaches us; nothing we say reaches the server.

## Why that rules out the code

In `simplexmq`'s `Server.hs`, `NEW` is handled directly by `processCommand`:

```haskell
Cmd SCreator (NEW nqr@NewQueueReq {auth_}) ->
  response <$> ifM allowNew (createQueue nqr) (pure (corrId, entId, ERR AUTH))
```

There is no concurrency slot and no server-side wait on this path — the `forkCmd`/`maxClientCmdWait`
timeout belongs to proxied commands and name resolution. So a server that received `NEW` would answer
`OK`, `ERR AUTH` or `ERR SYNTAX`. It answers nothing at all because it never saw it.

A client-side theory would also have to explain why a hand-written client sending a nine-byte `PING`
gets the same silence as the official v7.1.5 CLI.

## The one tested workaround that would tell us more

`--smp-web-port` moves relays to 443, which looks like a path around whatever is dropping the
outbound payload. In testing it did **not** help (the 443 handshake returned 0 bytes and the command
was silent), so this network blocks it on both ports.

## What would have to change for this to work

Either the network stops dropping outbound SMP payloads, or the bot talks to a relay over a transport
this network does not interfere with. There is no code change in the observer that fixes it, which is
why 0.6.3 stays blocked rather than being worked around.

## If it is revisited

Two things are settled and should not be re-argued:

- **The observer owns the bot instance** — it creates the database in its own state directory and
  supervises `simplex-chat` as a child, with attach-only as the escape hatch. A personal SimpleX
  client can never serve: it would send as the user, share history with private messages, and SQLite
  takes one writer.
- **The user installs the binary** (option 1). The observer detects it on `PATH` and refuses with the
  exact command rather than downloading and executing an 87 MB Haskell binary itself.

An onion-free broker is straightforward if ever needed — pass the server key with the clearnet
hostname only, no `.onion`:

```
-s "smp://<server-key>@smp4.simplex.im"
```

Confirmed: the resulting `brokerAddress` carries no onion host. It does not fix the command drop.
