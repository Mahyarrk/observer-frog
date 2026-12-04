# 0.8.1: a Windows wizard in the same exe

One executable. Double-click it and you get a wizard; run it with an argument and you get the CLI you
already have. Uninstalling cleans the installation and leaves the exe alone, because the exe is the
install media rather than part of what gets installed.

This is a Windows front end over the functions that already exist. `install`, `is_installed`,
`uninstall` and `stable_binary` do the work; the wizard only asks questions and reports outcomes.

---

## Status

| Package | State |
|---|---|
| W1 entry split | **done**: `wants_wizard`, console attach, tested |
| W2 three screens | **done**: Install, Manage, Result |
| W3 uninstall keeps the media | **done**: canonical-path guard, tested |
| W4 CLI must not regress | **done**: smoke tests, non-Windows build has no GUI |
| W5 size and startup | **measured**: 4.6 to 6.9 MB, not the 9 to 11 projected |

## Done when

1. Double-clicking `observer-frog.exe` on a machine with nothing installed opens a wizard offering to
   install, with a path, a port and a bind to confirm.
2. Installing writes per user, needs no elevation, and starts the service without a terminal.
3. Running the same exe again on an installed machine offers **Repair**, **Uninstall** and, when the
   running binary differs from the installed copy, **Upgrade**.
4. Uninstall removes the task, the firewall rule, the state directory and the config, and the exe that
   was run still sits where it was, runnable again.
5. `observer-frog install`, `uninstall --keep-data`, `serve`, `passwd` and every other subcommand behave
   exactly as they do today on all three platforms.
6. A non-Windows build is byte-for-byte the same behaviour as today: no GUI code compiled in, no new
   dependency, no size change.

---

## Measured before planning

| Fact | Value |
|---|---|
| egui (`eframe` 0.29, glow, no default features) cross-compiles to `x86_64-pc-windows-gnu` | confirmed |
| Bare egui exe on that target | **5.9 MB** |
| Current `observer-frog.exe` | **4.6 MB** |
| Build time with egui from cold | ~4m30s on the Mac |

So the Windows binary goes from roughly 4.6 MB to roughly 9 to 11 MB. That is the price of a GUI in
one file, and it is worth stating in the release notes rather than being a surprise.

---

## W1. The entry point splits, without forking the program

`main` currently parses argv and dispatches. Windows gains one decision before that:

```
no arguments + Windows + a desktop session
    -> wizard (eframe)
anything else
    -> today's CLI, untouched
```

Three rules that keep this from becoming two programs:

- **The GUI is a module, not a mode.** It calls the same `install::install`, `install::is_installed`
  and `install::uninstall`. A bug in installing is still caught by the existing tests.
- **`#![windows_subsystem = "windows"]` must not hide the CLI.** With that attribute a console build
  prints nowhere. The fix is `AttachConsole(ATTACH_PARENT_PROCESS)` on the CLI path, so a terminal run
  still shows output, and a double-click shows the wizard.
**stdout stops being enough.** Every `println!` in the install path also has to reach the wizard, so
the smallest honest change is a `report` sink that either prints or appends to the wizard's log pane,
decided once at startup.

## W2. The wizard itself

Three screens.

Install is the only one with questions:

| Field | Default | Notes |
|---|---|---|
| Install location | `%LOCALAPPDATA%\Programs\observer-frog` | per user, no elevation |
| Port | `8770` | |
| Bind | `0.0.0.0` | with a line saying the dashboard stays shut until the password is replaced |
| Add a service | none | optional, links to the catalog |

Then a progress view, then a result: *installed, reachable at `http://<ip>:8770`, sign in with the
default password and change it*. A button opens the browser.

**Manage**, shown when `is_installed` is true. Three buttons, and nothing runs silently:

Repair re-copies the binary, re-registers the task and re-adds the firewall rule.

Uninstall confirms first, then removes the task, the rule, the config and the state directory. It does
not delete the exe it is running from, which is both the requirement and the reason no `MoveFileEx`
scheduling, temp copy or reboot is needed.

Upgrade appears only when the running exe differs from the installed copy. It copies the new binary
over the stable path and restarts the task.

**Result**, one screen reused by all three, showing what changed and what to do next.

## W3. Uninstall keeps the install media

Today `uninstall` deletes the state directory, which holds the stable copy of the binary. That is
correct and stays. What changes is that it **never touches the exe that invoked it**, which today it
also does not, but only because `install` deletes the copy rather than the original.

The rule to encode and test: after `uninstall`, `current_exe()` still exists and still runs. The
existing message that names a binary outside the state directory becomes the normal case on Windows
rather than a footnote.

Consequence to state plainly in the wizard: the user can uninstall from the same file they installed
from, and install again from it later.

## W4. The CLI must not regress

The risk in this version is not the wizard; it is that adding a GUI breaks the command line. So:

- Every existing subcommand gets a smoke test that runs it and checks the exit code.
- A test asserts that a non-Windows build has **no** egui in its dependency tree.
- A test asserts that arguments which look like a command never open a window.
- `--no-install` keeps meaning what it means today: run once, persist nothing.

## W5. Size and startup

egui pulls in a windowing stack and a GL renderer. Two things to hold down:

Keep the feature list short: `default-features = false` with only `default_fonts` and `glow`. That
leaves out wgpu, the accessibility layer and native file dialogs. The 5.9 MB figure above is with
this configuration.

The wizard should appear in well under a second on the Surface. When it does not, the cause is almost
always font loading, so embed a single font with `include_bytes!` rather than the default set.

If the size turns out unacceptable, the fallback is the same wizard in a webview: ship the exe as it
is today and open a local page in the user's browser. That loses the single-artifact feel and is
recorded here so it is not re-argued from scratch.

---

## Tests

| Test | Pins |
|---|---|
| `the_wizard_never_runs_when_an_argument_is_given` | CLI precedence over GUI |
| `uninstall_leaves_the_running_exe_in_place` | the requirement, asserted against a temp copy |
| `repair_is_idempotent` | two repairs leave one task and one binary |
| `upgrade_is_offered_only_when_the_binary_differs` | version comparison logic |
| `a_non_windows_build_has_no_gui_dependency` | the Unix binary is unchanged |

The GUI itself cannot be unit-tested honestly. It gets a manual sheet: install, manage, repair,
uninstall, then install again from the same file.

---

## Order of work

1. W3 and W4 first: the uninstall rule and the CLI smoke tests, both without any GUI. They are the
   parts most likely to be got wrong, and they can land before egui is introduced.
2. The entry-point split with a placeholder window, so the dispatch is proven before the UI exists.
3. W1's console reattachment and the report sink.
4. W2's three screens.
5. W5 feature diet and startup measurement on the Surface.
6. Manual sheet, then release.

---

## Deliberately not doing

- A separate installer executable, an `.msi`, or an Add/Remove Programs entry. One file was the
  requirement; a second artifact would be the thing we are avoiding.
- Code signing. Noted as a known friction, not a task.
- A GUI on Linux or macOS. egui would make it possible, and it is not wanted yet.
- Self-deletion tricks for the running exe. Removing the requirement removed the problem.
- A service account, elevation, or anything that changes the per-user decision already made.
