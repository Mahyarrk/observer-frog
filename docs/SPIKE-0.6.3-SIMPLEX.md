# 0.6.3 SPIKE: SimpleX

**Verdict: BLOCKED on a client that does not exist on any of our machines. The transport question is
answered; the ability to test it is not.**

_Update: a client now exists and has been tested. The blocker is the network — every SMP relay answers
the handshake and then ignores every command sent to it — an inference that turned out to be **wrong**.
See [SIMPLEX-FINDINGS.md](SIMPLEX-FINDINGS.md) for what was actually happening.
for the evidence. The reasoning below still stands._

Written before any code, which is what this version's WP1 asked for.

---

## What SimpleX actually is

Every notification route so far is an HTTP POST. SimpleX is not, and this was the version's stated
risk. Its own documentation is unambiguous:

> CLI WebSockets API allows to: send and receive messages and files.

> Each command your bot sends to CLI should have this JSON format:
> `{"corrId": "<any unique string>", "cmd": "<command string>"}`

> When command is processed, CLI will send a response as a WebSockets message in this format:
> `{"corrId": "...", "resp": {"type": "<response record tag>", ...}}`

So a message requires a **running `simplex-chat` process** holding a database of its own, a
WebSocket connection to it, a bot profile, an established contact, and a correlation-id queue
mapping responses back to commands. That is a different class of dependency from "an ntfy server
exists somewhere": this project would depend on another binary being installed, configured,
connected and running on the same machine.

## The six questions WP1 asked, answered

**1. Can a message be sent without a per-message subprocess?**
Yes — the WebSocket API exists precisely for this. `simplex-chat -p <port>` exposes it, and a
connection can be held open. The CLI also supports one-shot command execution for scripts, which
would spawn a process per message.

**2. What happens when the client is not running?**
Unanswered empirically, but by construction the connection fails to open. That is a fast failure
rather than a queue, which is the behaviour we would want anyway.

**3. Does it need a pre-created bot contact, and how is that documented?**
Yes. A bot profile must exist (`/create bot <name>` or `--create-bot-display-name` on first run),
and the recipient must have **connected to that bot** — SimpleX is contact-based, and a bot cannot
message a stranger any more than Telegram's can initiate a conversation. So the operator workflow is:
create the bot, publish its address, have the receiving client connect once.

**4. Can two sinks of the same kind coexist?**
Only with two profiles or two clients. One client connection, one command stream — two recipients
would be two `corrId` targets on the same connection, which the API can do, but the config field
would need to be a recipient *address* rather than a port.

**5. What does an unreachable client look like, and is it distinguishable from a refusal?**
Connection refused versus a WS error response — distinguishable in principle, untested in practice.

**6. Does any of it require a file the CLI owns that a systemd unit could not read?**
Yes: the CLI's database (`~/.local/share/simplex-chat/` by default) and its key material. A unit
running as a different user could not read it. The service would have to run as the operator.

## Why this is blocked rather than merely hard

```
$ which simplex-chat          → not on PATH
$ ls /Applications/SimpleX*   → no SimpleX app
$ ls ~/Library/Application Support | grep -i simplex → nothing
$ brew info simplex-chat      → not in brew
```

No SimpleX client on the Mac, and by the earlier inventory no SimpleX install on the laptop beyond a
file-transfer daemon (`xftp-server`), which is a **different program** and cannot send chat messages.

Writing a WebSocket client against a protocol I cannot run would produce code that compiles and has
never spoken to its counterpart. That is the same class of claim as a catalog entry with an
unverified process name, and this project has a standing rule against it: the WireGuard note was
wrong for weeks because nobody checked.

## What would unblock it

One of:

1. **He installs `simplex-chat` on the laptop** and creates a bot profile. The spike then runs for
   real, and the implementation is a day's work.
2. **He says the SimpleX client is somewhere I have not looked** — a phone, another machine, a
   container. Then the transport is settled and only the bot profile is missing.
3. **He confirms he does not use SimpleX for this**, in which case 0.6.3 is declined and the reason
   is documented on the roadmap rather than quietly dropped.

## What I did not do

I did not add a `simplex` sink kind, a config field, or a card. A sink with no working sender is
worse than an absent one: it appears in Settings, it accepts a save, and it fails silently at 3am —
which is the exact failure mode this whole version exists to avoid.

The design is fully specified above, so the work is a thin implementation the moment a client exists.
