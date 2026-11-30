# Testing against a live install

Rules for anyone — human or agent — running tests against observer-frog. They exist because of a
specific failure that happened three times in one session and was invisible each time.

## Never let a test touch the operator's real database

The default `db_path` resolves to the live install's database. A test that supplies its own **config
file** but not its own `db_path` still writes to the real one, because `db_path` falls back to
`default_db_path()` when absent.

That is how an agent overwrote a working operator password three times. Every test reported success —
it was signing in with the password it had just set — and the only person who noticed was the
operator, locked out.

**The rule:**

> A test that can write to `settings`, `password_hash`, `password_must_change` or `session_secret`
> must set `db_path` to a path under a temporary directory. A config file alone is not isolation.

```toml
# WRONG — writes to the live install's database
[serve]
enabled = true
port = 21991

# RIGHT — own database, own state
db_path = "/tmp/of-test-XXXX/status.db"

[serve]
enabled = true
port = 21991
```

Assert it before the test does anything else:

```bash
# The database the process will actually use must be the one you created.
test -f "$TMP/status.db"
```

## Never run `passwd` against a live config

`passwd` modifies the database named by the config it is given. Running it with a production config
to "check the CLI works" resets the operator's credential. If a password test is needed, copy the
config to a temp path first and point `db_path` inside the temp directory.

## Never call an auth endpoint with a write intent as a probe

`POST /api/auth/password` with a valid `current` **changes the password**. There is no dry-run.

To prove the endpoint works without changing anything, assert on the rejection of a *wrong* current
password instead:

```bash
# Safe: proves the handler validates, and cannot succeed.
curl -s -X POST .../api/auth/password -d '{"current":"deliberately-wrong","password":"x"}'
# Expect 403 "the current password is not right"
```

`POST /api/auth/login` is safe — it only mints a session.

## Reading the database to check state is fine

Verifying that a stored hash matches an expected value is read-only and costs nothing. Prefer it over
any test that writes:

```bash
python3 - <<'PY'
import sqlite3, bcrypt
h = sqlite3.connect(db).execute(
    "select value from settings where key='password_hash'").fetchone()[0]
print(bcrypt.checkpw(b"candidate", h.encode()))
PY
```

## Kill the child before deleting its directory

A test that spawns a child process (or starts the service) leaves something holding its port if the
test exits early. The next run then fails for a reason that has nothing to do with the code under
test — this cost an hour during 0.6.3. Always `pkill` the exact child and confirm the port is free
before removing the temp directory.

## Leave the install running

Tests that stop the service must restart it and verify `/api/health` returns 200 before finishing. A
test that leaves the dashboard down is a worse outcome than the bug it was investigating.
