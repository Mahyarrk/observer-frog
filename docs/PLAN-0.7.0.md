# 0.7.0: a detailed plan

The theme is "installable on a phone, and push that arrives". One subject: notifications that reach
the operator when the app is not open, on the two phones actually carried.

The previous version made the software installable on a machine. This one makes it installable on a
*phone* — which is a different sentence, because iOS and Android disagree about what a web app is.

## The findings that shape everything

Three, all verified against the tree rather than recalled.

**One: the shell is already a PWA.** `manifest.json` has `display: standalone`, `scope`, a theme
colour and four icon entries. `sw.js` is a network-first shell cache with a versioned name
(`observer-frog-shell-v82`) that already calls `skipWaiting()` and `clients.claim()`. So 0.7.0 is
**push plus the install affordance**, not a PWA from scratch. What is missing is visible in one grep:
`sw.js` has `install`, `activate` and `fetch` listeners and **no `push` or `notificationclick`
listener at all**.

**Two: the web-push crate does not fit this codebase.** The obvious dependency is `web-push` 0.11.0,
and it is the wrong shape here on two counts:

- It is **async**. Its normal dependencies are `async-trait`, `futures-lite`, and an HTTP client
  choice of `hyper` 0.14, `hyper-tls` or `isahc`. This program has no runtime: no tokio, no async
  anywhere, `ureq` for every outbound call and a thread per listener. Adopting it means adopting an
  executor for one feature.
- `hyper` 0.14 is a dead branch — current is 1.x. Pinning an abandoned HTTP stack into a program
  whose only promise is a static binary is a cost paid forever for one function.

Meanwhile the actual work splits cleanly:

| Piece | Crate | Pulls in |
|---|---|---|
| RFC 8291 payload encryption (`aes128gcm`) | `ece` 2.4.2 | **openssl**, by default |
| ES256 signing of the VAPID JWT | `p256` 0.14 | pure Rust, already in `rustls`' family |
| The bearer JWT itself | written in-tree | — |

And `ece`'s `openssl` is a **non-default feature** (`default = ["backend-openssl", "serializable-keys"]`).
Turning defaults off keeps the musl static build honest, which the release policy depends on. So the
decision is **`ece` with `default-features = false` + `p256`**, not `web-push`.

**Three: push is not a dead-man's-switch channel, and must not be sold as one.** A push is sent *by
the head*. A head that is down sends nothing. The 0.6.0 switch exists precisely because the head
cannot speak for itself, and it speaks through ntfy and Telegram — third parties that do not go down
with it. Push therefore **sits beside** ntfy, and the UI must say so, or the operator will turn off
the channel that survives a head failure because it looks redundant.

## What this reverses

Nothing in `docs/DESIGN.md`. One note worth recording: a push subscription is the first piece of
state in this program that belongs to a *device* rather than a machine or a service. The schema so
far is all about machines. `push_subscriptions` is a third axis, and it is the first table whose rows
can be **deleted by a remote party's answer** (a `410`).

## Decisions

1. **`ece` with `default-features = false`, plus `p256`.** Rejected `web-push` for being async and
   rustls-incompatible; rejected hand-rolling RFC 8291 because the failure mode is silent (payloads
   the push service accepts and the device cannot decrypt) and the `ece` crate is 2M downloads with
   the reference implementation's exact semantics.
2. **The VAPID key pair is a file beside the database, `${data_dir}/vapid.pem`, mode 0600.** This
   follows the precedent already set by `tls-cert.pem` / `tls-key.pem`, which are files in the same
   directory written through a random temp name and an atomic rename. Not a `settings` row: a private
   key in a SQLite row lands in every `VACUUM INTO` backup, `.db-journal` and any `cp` of the file.
   Not both: two homes for one secret means one of them is stale and nobody knows which.
3. **The key is generated on first push use, not at install.** A machine that never pushes owns no
   private key. Generated once, never rotated automatically: rotation invalidates every existing
   subscription, so it must be an explicit, warned action.
4. **`push_subscriptions` is keyed by the endpoint's SHA-256, not the endpoint.** Endpoints are long
   URLs containing the push service's capability token; hashing them keeps a string that is a
   credential out of an indexed column and out of any log line. One row per device.
5. **A `410` or `404` deletes the row immediately, in the same transaction as the send attempt's
   failure.** Never retried, because the endpoint is dead by definition and retrying burns the push
   service's patience.
6. **The iOS page does not offer a subscribe button when uninstalled.** iOS cannot receive push from
   Safari at all unless the site is on the Home Screen. A button there would raise a permission
   prompt that cannot succeed, so the page explains Share → Add to Home Screen instead. This is
   detection, not a guess: `display-mode: standalone` plus `navigator.standalone`.
7. **The test button proves delivery.** It waits for the push service to accept the send and reports
   the real failure — `410`, expired JWT, bad key — rather than saying "sent" the moment a request
   left the process. This is the same rule the 0.6.4 test message established.
8. **No badge counts, no silent pushes, no notification categories beyond one action.** Every push
   carries an action that opens the affected service. More than that is a notification system, which
   this is not.

## The platform difference that shapes the code

| | iOS 16.4+ | Android (Chrome) |
|---|---|---|
| Push in a browser tab | **never** | works, less reliably |
| Requires Home Screen install | **yes** | no, but recommended |
| Install affordance API | none exists | `beforeinstallprompt` |
| Permission prompt | must follow a user gesture | same |
| Subscription lifetime | rotates on reinstall | rotates more often |

So the install view has two shapes, chosen by what the browser reports, and only one of them has a
button.

## Work packages

### WP1: the crypto, isolated

`rust/src/push/crypto.rs`. Two functions, both pure:

- `vapid_header(endpoint_origin, private_key, now)` → the `Authorization: vapid t=…,k=…` string. The
  JWT is ES256 over `{aud, exp, sub}`; `exp` is 12 hours, not 24, because the push services have been
  tightening. `aud` is the endpoint's **origin**, not the full endpoint — getting this wrong is the
  single most common `401` in web push.
- `encrypt(payload, p256dh, auth)` → the `aes128gcm` body.

Tests: a fixed RFC 8291 test vector decrypts to the expected plaintext, and a JWT produced by the
code verifies with `p256`'s verifier using the public key. No network in this package at all.

### WP2: the table, and its lifecycle

`push_subscriptions` in `db.rs`, schema version 12: endpoint digest (primary key), endpoint,
`p256dh`, `auth`, node id, user agent, created timestamp, last-delivered timestamp. Plus
`delete_subscription`, and the `410` path proven by a unit test that hands the delete function a
canned response.

### WP3: subscribe, unsubscribe, and the list

Three routes on the dashboard listener, operator-gated like every other write:
`POST /api/push/subscribe`, `POST /api/push/unsubscribe`, `GET /api/push/subscriptions`. The
subscribe route validates the shape of `endpoint`, `keys.p256dh`, `keys.auth` before storing — a
malformed subscription that is stored is a `500` on the next outage, at the worst possible moment.

### WP4: the send path

One function, `push::send(event)`, called from the same place the other sinks are called. It must not
block the poller: a thread, a bounded queue, and a send timeout of 10 seconds — the same shape as the
existing sink fan-out. Every failure is categorised: `Gone` deletes, `Refused` logs, `Timeout` logs
and counts.

### WP5: the service worker listeners

`push` → `showNotification` with the alert's title and body, plus an action. `notificationclick` →
focus an existing client if one exists, otherwise `openWindow` at the service. Both must survive the
shell cache being cold, so neither uses the cache.

### WP6: Settings → Notifications → Push

A card with: the public key (copyable), the device list with a remove button each, a test button that
proves delivery, and the sentence about what push cannot do — it cannot report the head being down,
so ntfy or Telegram must stay on. The card is hidden entirely when the listener is not on TLS,
because web push requires a secure context and a button that cannot work is a lie.

### WP7: the install view

Two shapes. Installed: nothing, it is already an app. Not installed on Android: a button calling
`prompt()` on the captured `beforeinstallprompt` event. Not installed on iOS: the Share → Add to Home
Screen instructions, in words, with the icon it is looking for. Not installed on a desktop browser:
one line saying it can be installed, with no ceremony.

### WP8: documentation

`docs/GUIDE.md` gains an install-and-push section; `README.md` gains one sentence and a link, because
the README is not the manual. `docs/DESIGN.md` gains the decisions above. The ROADMAP's "not doing"
list gains nothing — nothing here was previously refused.

## Order and shape

WP1 and WP2 in parallel; WP3 depends on WP2; WP4 depends on WP1 and WP3; WP5 depends on WP4;
WP6 and WP7 depend on WP5; WP8 last. Nothing ships until a real iPhone and a real Android device
have each received an alert with the app closed — the same evidence standard as 0.6.4's graphs,
which were not called shipped until the rollup rendered on the real screen.

## Done when

- A subscription on a real iPhone, installed to the Home Screen, receives an alert **with the app
  closed**.
- The same on real Android.
- An uninstalled iOS visit explains installation and offers no dead button.
- A revoked subscription is deleted on the first `410`/`404`, proven by a test that asserts the row
  is gone rather than that a retry was scheduled.
- The VAPID private key backs up and restores into a second database, and a subscription created
  against the first still delivers — proven, not reasoned.
- `notify.rs`'s sink fan-out is unchanged in behaviour; push is one more sink, and the existing
  ntfy/webhook/Telegram tests still pass unmodified.
- Both release binaries still build: `x86_64-unknown-linux-musl` statically, with no openssl linkage.

## The gate this version must not fail

The Linux asset is currently `static-pie linked`. `ece`'s default feature would drag in openssl and
silently make the binary depend on a system library, which would be discovered by a user, not by CI.
The build check is therefore part of "done": `ldd` on the musl artefact must still say `statically
linked`.

## Not in this version

- **Windows.** Still 0.7.5, still gated on a machine existing.
- **Push as a head-death channel.** Impossible by construction; see decision 3 and the note above.
- **Notification actions beyond one.** An action that opens the service is enough.
- **A push server inside the product.** Push is a protocol spoken to Apple, Google and Mozilla; there
  is nothing to host.
- **Per-service subscriptions.** One device receives everything or nothing. Filtering is a settings
  surface nobody has asked for, and the first thing to rot.

## Open decisions this version must settle

1. **Whether a tail can subscribe.** The dashboard is head-only today, and push sends from the head.
   A tail's operator would be subscribing to another machine's phone. Lean: no — the head's operator
   subscribes, and the tail never owns a push key.
2. **What happens to subscriptions when the node they mention is removed.** Lean: they stay; they are
   device permissions, not service records.
3. **Whether `last-delivered` is shown per device in the UI.** It is the only evidence the card can
   offer that a device is real and still working, so probably yes, as a quiet timestamp.
