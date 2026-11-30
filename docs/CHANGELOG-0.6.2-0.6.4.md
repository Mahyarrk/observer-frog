# 0.6.2 – 0.6.4

Two versions shipped, one blocked on something that does not exist yet.

## 0.6.2 — Telegram

Alerts through a bot you create with **@BotFather**. No account, no phone number, no client library:
a bot token and a chat id, over the same HTTP path every other route uses.

**Where messages go.** A direct chat is the documented path and a channel is supported. That order
is not a preference: a bot cannot start a conversation, so a direct chat needs one press of **Start**
and nothing else, while a channel needs an administrator grant that can be revoked without anyone
noticing. An alert in a channel nobody is watching is an alert that did not happen.

**Five failures, five messages.** Telegram is the first route where the operator's mistake has more
than one shape, and a single "failed" would hide four of them:

| Telegram says | The operator is told |
|---|---|
| `401` | the bot token was refused |
| `404` | the token was refused — the bot may have been deleted |
| `403` blocked | this account has blocked the bot |
| `403 no rights` | the bot cannot post there; make it an administrator |
| `400 chat not found` | **press Start in the bot first** |
| no answer | Telegram did not answer |

That fourth row matters most: `chat not found` almost always means the bot has never been messaged,
and it reads like a wrong id.

**A recovery is quiet.** `disable_notification` is set for anything below outage priority. A phone
that buzzes for good news teaches you to ignore the phone.

### Two bug fixes this version forced out

**The bot token leaked through transport errors.** `ureq` embeds the request URL in its error
string, and Telegram's token lives in that URL's path — so a failed request printed a working
credential into a log line and into the HTTP response. `redact_token` now scrubs it, and a test pins
the behaviour. Any future route that puts a secret in a URL must do the same.

**`force_poll` queued notifications and never flushed them.** Every other caller of
`Notifier::submit` pairs it with `flush`; the manual-refresh path did not, so a transition seen by
pressing the refresh button sat in the digest until a scheduled wave happened to deliver it. This is
why the first end-to-end test showed a recovery message but no outage message.

## 0.6.3 — SimpleX: built, then withdrawn

> **Withdrawn.** SimpleX has been removed from the codebase entirely: the four modules, the five HTTP
> routes, the settings card and its documentation are gone. Sending worked, but the contact-approval
> flow did not surface a request reliably enough to trust, and supervising a third-party chat client
> was more moving parts than the route was worth. The section below is kept as history.

## 0.6.3 — SimpleX: blocked, and why

SimpleX has no HTTP endpoint. It is a WebSocket protocol against a running `simplex-chat` client,
with a bot profile, an established contact and a correlation-id queue. That answers the transport
question the spike was asked.

There is no SimpleX client on the Mac, and none on the laptop beyond a file-transfer daemon that
cannot send chat messages. A sink written against a protocol I cannot run would appear in Settings,
accept a save, and fail silently at 3am — worse than an absent one. So the sender was not written.

See [SPIKE-0.6.3-SIMPLEX.md](SPIKE-0.6.3-SIMPLEX.md) for the six answered questions and the three
ways to unblock it.

## 0.6.4 — thirty days, drawn

Uptime and latency per service over 30 days, from `hourly_rollup`, which has been collecting since
the first commit and had never been looked at.

Inline SVG. No charting library: 720 buckets is smaller than any dependency, there is no build step,
and the one-binary rule holds.

**Two rules, because a chart that misleads is worse than no chart:**

*An hour with no samples is a gap, never a zero.* A machine switched off for a day must not render
as perfect uptime, and an absent latency must not render as 0 ms. The API returns `null` and the
frontend draws nothing there. Verified against a fixture with a deliberate 60-hour hole: 660 points
returned, the hole appears as a single 61-hour gap, zero points claim zero latency.

*Degraded is its own colour.* A band showing only up and down turns a service that spent a week
answering slowly into a green line.

The latency line breaks at both a gap **and** a null-latency outage hour, because a straight line
across either claims a measurement nobody took. The first implementation drew straight through; the
test caught it at 1 segment where there should have been 3.

## Tested

`152 unit tests, 0 warnings`. Beyond them:

- the request shape Telegram receives, byte for byte, against a fake Bot API
- all six failure messages produced by real responses
- the token never appearing in an error
- a real up→down transition delivered loudly and its recovery delivered quietly
- the series endpoint against 660 seeded hours with a real outage and a deliberate hole
- the chart function extracting and running from the *served* 130 KB shell, which also confirms the
  whole file still parses

## Notes

- `sh` is not the only thing that can fail a `push`; a doc example with a plausible bot id reads like
  a credential at a glance. Two older docs still carried hostnames from the 0.6.1 test rig — scrubbed.
- The head had 14 services with 60–81 hours of real rollup data on first run of the chart.
