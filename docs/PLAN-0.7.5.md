# 0.7.5: more services, marked experimental

**Why this version:** the catalog has 23 entries, all picked because they run on machines I own. That
is the wrong qualification for a catalog. The right one is "software other people actually run", and
I cannot test most of it. So this version adds a second class of entry: real, verified against the
project's own source, and labelled so nobody mistakes my guess for my experience.

The version is small on purpose. Entries are data, and the only code that changes is the label, the
grouping and the two places that render a list.

## Done when

An operator opens Settings → Services → Add, sees a list where tested entries come first in
alphabetical order and experimental ones follow under their own heading, adds an experimental service,
and the resulting card carries an `EXP` badge. Discovery offers an experimental service only when its
signature matches. A port shared by two candidates is offered for both, never silently resolved to
whichever entry happened to be parsed first.

## The four rules an entry must satisfy

1. **Real default install port.** Taken from the project's own documentation or source, not from a
   blog post and not from memory. Where a project ships a compose file, that file wins.
2. **A signature that proves identity.** For every `http` entry, a `verify_contains` fragment that
   appears in the body, the final URL or the `Server` header of a live service. `parse()` already
   rejects an `http` entry without one. A `tcp` entry is allowed only where no HTTP endpoint exists,
   and its notes must say that it proves a listener and nothing more.
3. **Famous and self-hosted in numbers.** If r/selfhosted would not recognise the name, it does not
   belong in a catalog whose purpose is answering "is the thing I run still up".
4. **No port collision with an already-tested entry.** Collisions among experimental entries are
   allowed, and the observer must still be able to tell them apart. See the next section. This rule
   exists so a new entry can never make an existing, working card ambiguous.

## Telling two services on one port apart

Discovery already has the right shape: `candidates()` walks the catalog and probes **each entry's own
signature against that entry's own port**, so Grafana on 3000 and Gitea on 3000 are two independent
checks on one socket. Whichever answers its signature becomes available; the other reads "nothing
recognised". No disambiguation table is needed, and none should be added.

Three consequences follow, and each is a task:

- **`candidates()` must not stop at the first match on a port.** It does not today, but the loop is
  implicit rather than stated. A test pins it: two entries sharing a port, one signature matching and
  one not, must produce one `available` and one `not running`.
- **The add form must not prefill a colliding port as if it were that service.** When the operator
  picks Gitea and port 3000 already answers as Grafana, the form says so and asks, rather than writing
  a block that will read `degraded` for ever with `detail` blaming the wrong thing.
- **Two cards on one port are legal and must look it.** The dashboard groups by service id, not by
  port, so nothing collides at render time. A test asserts two services with the same `ports` string
  both render.

## The EXP label

`expected_off` already exists as a catalog field with a similar shape, and it is the precedent to
follow: a field on the entry, carried to the API, read where it matters.

```toml
[[catalog]]
id = "grafana"
name = "Grafana"
group = "Monitoring"
probe = "http"
default_port = 3000
verify_path = "/api/health"
verify_contains = "\"database\""
experimental = true
notes = "Dashboards. /api/health returns {\"database\":\"ok\",\"version\":...}, and 503 when its database is down."
```

- **`experimental` is a bool on the entry**, defaulting to `false`. Absence means tested. A field that
  defaults to `true` would relabel the entire existing catalog on upgrade, which is the opposite of
  what it is for.
- **The badge is text, not colour.** `EXP` sits beside the group on the card, and the add list shows
  the same marker, because the point is that the operator knows before installing rather than after.
- **It says what it means in one place.** The Services tab carries one sentence: experimental entries
  are verified by their signature but have not been run on the maintainer's machines, so the operator
  is the one testing it.
- **Never sort experimental entries into the tested list by accident.** The sort makes the boundary
  visible; a mixed list defeats the label.

## The add list

Settings → Services → Add currently renders catalog order. It becomes two sections:

```
── Tested ──────────────
  9router            Audiobookshelf is not here…
  Docker
  Hermes Agent
  … alphabetical by name …

── Experimental ───────
  Grafana         EXP
  Immich          EXP
  … alphabetical by name …
```

Alphabetical by display name inside each section, not by id and not by group. Group stays on the card
and stays in the config; it is not the sort key, because an operator looking for Grafana scrolls to G.

The existing behaviour that an already-monitored entry is muted under its own heading is unchanged and
applies to both sections.

## What lands

### 1. The field and the badge

`catalog::Entry` gains `experimental: bool`, parsed with `false` default, carried through the API, and
rendered as an `EXP` marker in the add list and on the card. One test for the parser default, one for
the API shape, one for the render.

### 2. The sort

One function that orders candidates: tested first, alphabetical by name within each section. Tested
directly rather than through a snapshot, because sorting is the whole feature.

### 3. Discovery on a shared port

A test with two synthetic entries on one port, one matching and one not, asserting exactly one becomes
available. No production code should need to change; if it does, that is the finding and it gets its
own commit.

### 4. The catalog additions

Every signature below was read out of the project's own source or documentation while writing this
plan, and the quoted response is what that source emits.

| Service | Port | Verify | Source of the claim |
|---|---|---|---|
| Grafana | 3000 | `/api/health` contains `"database"` | `pkg/api/http_server.go`, `healthResponse` struct |
| Prometheus | 9090 | `/-/healthy` contains `Healthy` | `web/web.go`, `fmt.Fprintf(w, "%s is Healthy.\n", …)` |
| Uptime Kuma | 3001 | `/` contains `Uptime Kuma` | its SPA shell; the page title carries the name |
| Immich | 2283 | `/api/server-info/ping` contains `pong` | `server.controller.ts` → `ping(): { res: 'pong' }` |
| Audiobookshelf | 13378 | `/status` contains `audiobookshelf` | `Server.js`, `app: 'audiobookshelf'` |
| Jellyfin | 8096 | `/System/Info/Public` contains `Jellyfin` | `SystemController.cs`, `[HttpGet("Info")]` under `/System` |
| Home Assistant | 8123 | `/manifest.json` contains `Home Assistant` | the frontend manifest |
| Node-RED | 1880 | `/` contains `Node-RED` | its editor shell title |
| MinIO | 9001 | `/` contains `MinIO` | console on 9001, API on 9000 |
| Nextcloud | 8080 | `/status.php` contains `installed` | `status.php` is Nextcloud's own unauthenticated status endpoint |
| Paperless-ngx | 8000 | `/accounts/login/` contains `Paperless` | its Django login page |
| Navidrome | 4533 | `/ping` contains `pong` | Subsonic-compatible ping; **lowest confidence of the set** |
| Mattermost | 8065 | `/api/v4/system/ping` contains `"status":"OK"` | `api4/system.go`, `getSystemPing` |
| n8n | 5678 | `/healthz` contains `ok` | its health endpoint; **verify against a live instance before shipping** |
| PocketBase | 8090 | `/api/health` contains `API is healthy` | `apis/health.go`, `Message: "API is healthy."` |
| Passbolt | 443 → **8443 taken, so 8088** | `/healthcheck/status.json` contains `success` | `config/routes.php`, `/healthcheck` scope |
| Rocket.Chat | 3000 | `/api/info` contains `version` | its public info endpoint |
| Gitea | 3000 | `/api/v1/version` contains `version` | its version endpoint, unauthenticated |
| Chatwoot | 3000 | `/api` contains `Chatwoot` | Rails `/api` root |
| Plex | 32400 | `/identity` contains `MediaContainer` | its unauthenticated identity document |
| CouchDB (Obsidian LiveSync) | 5984 | `/` contains `Welcome` | CouchDB's own welcome body |

Two entries need a decision recorded rather than a default:

- **Passbolt ships 80/443 by default.** 443 is not in the catalog and 80 is nginx's, so its entry
  carries port 8088 with a note that this is a deliberate deviation from the upstream default and why.
  An entry that quietly claims a port nobody uses would fail the first rule.
- **Obsidian has no server.** Its sync is a plugin talking to CouchDB, so the entry is CouchDB, named
  for what it is, with Obsidian LiveSync in the notes. An entry called "obsidian" that probes CouchDB
  would be a lie about what is running.
- **Plex** is `http` against `/identity`, which returns XML, so `contains` checks for `MediaContainer`
  rather than an HTML title.

### 5. Documentation

The one doc gains a paragraph on the experimental class and the sort order, and the catalog table is
regenerated from the file rather than typed.

## Deliberately not in this version

Windows (0.8.0), and any change to how a probe decides `up`. Also not: an "unknown service" fallback
that guesses by port number alone. A card that says "something is on 3000" is worse than no card.

## Open question, to settle before the build starts

`verify_contains` is a single substring. Four of the new entries live on port 3000, and two of them
(Gitea, Rocket.Chat) both answer a JSON body containing the word `version`. Substring matching alone
would let one answer for the other. Either each entry's fragment gets more specific, so `"version"`
gives way to something unique to that project, or `verify_contains` grows a second matcher. The
cheaper answer is the first, and it should be settled by inspecting real responses on port 3000 before
any entry is committed.
