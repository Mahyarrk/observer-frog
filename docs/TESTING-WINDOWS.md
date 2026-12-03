# Windows manual test sheet

Everything here happens on the **Surface**. The Mac is only needed for a couple of checks and is
named where it matters. Work top to bottom: each step says what you should see, so a step that looks
fine but printed the wrong thing is a failure, not a pass.

Some commands need an **Administrator PowerShell**, marked as such. Everything else runs as you.

---

## Step 0. Get the binary onto the Surface

On the **Mac**, the exe is built at:

```
~/workspace/github/observer-frog/rust/target/x86_64-pc-windows-gnu/release/observer-frog.exe
```

Copy it over the network (from the Mac):

```bash
scp -i ~/.ssh/windows-box \
  ~/workspace/github/observer-frog/rust/target/x86_64-pc-windows-gnu/release/observer-frog.exe \
  user@192.0.2.10:C:/Users/you/observer-frog.exe
```

A Microsoft account often truncates the profile name to five characters.

**Expected:** the file is about 4.6 MB.

---

## Step 1. First run, no install

On the Surface, in a normal PowerShell:

```powershell
C:\Users\you\observer-frog.exe --version
C:\Users\you\observer-frog.exe
```

**Expected:**
- `--version` prints `observer-frog 0.7.8`
- The second command prints a short block: `serving http://127.0.0.1:8770/`, the node name
  `MyTablet`, `0 service(s), poll every 30s`, and the database path ending in
  `AppData\Local\observer-frog\status.db`
- It also warns that you are still on the default password. That is correct at this stage.

Leave it running and open `http://127.0.0.1:8770/` in a browser on the Surface.

**Expected:** the dashboard loads and shows CPU, memory, disk and uptime. You will be asked to sign in
and change the password; do that now and remember it.

Stop it with `Ctrl+C` before the next step.

---

## Step 2. Install

```powershell
C:\Users\you\observer-frog.exe install
```

**Expected output, roughly:**

```
wrote a default config to C:\Users\you\AppData\Roaming\observer-frog\config.toml
installed as C:\Users\you\AppData\Roaming\observer-frog\observer-frog.task (head)
  binary C:\Users\you\AppData\Roaming\observer-frog\observer-frog.exe
  config C:\Users\you\AppData\Roaming\observer-frog\config.toml
```

and no `cannot register the scheduled task` line, and no firewall warning.

**Check what it actually did:**

```powershell
schtasks /Query /TN "observer-frog" /FO LIST
Get-NetFirewallRule -DisplayName "observer-frog" | Select DisplayName,Enabled,Profile
Get-NetTCPConnection -State Listen -LocalPort 8770
```

**Expected:**
- the task exists and its **Status is `Running`**
- the firewall rule exists with **Profile = `Any`** (not `Private`)
- port 8770 is listening on `0.0.0.0` or `::`

> If the firewall profile reads `Private`, the dashboard will not be reachable from other machines and
> everything else will look fine. That exact mistake cost a whole diagnosis during development.

---

## Step 3. Reach it from the Mac

On the Mac:

```bash
curl -s --max-time 8 http://192.0.2.10:8770/api/health
```

**Expected:** `{"ok":true,"uptime_s":...}` with HTTP 200.

Then open `http://192.0.2.10:8770/` in the Mac's browser and sign in with the password from step 1.

**Expected:** the Surface's dashboard, showing the Surface's own CPU, memory and disk.

---

## Step 4. Add a service so a probe actually runs

In the dashboard: **Settings → Services**, and add **Syncthing** if it is not installed, or any service
you actually run on that machine.

**Expected:** the card appears and its state is either `up` or `down` with a real reason. A card stuck
at `down` with "not running" for something that *is* running is a probe failure. Note it.

Also check the services dropdown: **`hermes-desktop`, `v2raya`, `docker` and `wireguard` should not be
offered on Windows.** That is the per-platform catalog working.

---

## Step 5. Sign out and back in

This is the test the development spike could not do.

1. Sign out of Windows (Start → your avatar → Sign out).
2. Sign back in.
3. Wait about 30 seconds after the desktop appears, then on the Mac:

```bash
curl -s --max-time 8 http://192.0.2.10:8770/api/health
```

**Expected:** 200 again, without you running anything.

**If it is not listening**, the logon trigger is not firing. Report that. It is the single most
important unknown in the whole port.

---

## Step 6. Reboot

Restart the Surface properly, sign in, wait a minute, then from the Mac:

```bash
curl -s --max-time 8 http://192.0.2.10:8770/api/health
```

**Expected:** 200 again.

This is the "install once, setup and forget" claim. If step 5 passed and step 6 failed, say so
separately, because they are different mechanisms.

---

## Step 7. Pause, including indefinitely

In the dashboard, use the **Pause** dropdown next to the node name.

1. Choose **Until I resume**.
2. **Expected:** the label reads `Paused · indefinitely`, and it still says that after a page refresh.
3. Wait two or three minutes. **Expected:** it does not revert on its own.
4. Choose **Resume now**. **Expected:** the label goes back to `Pause`.

Also try **15 minutes** once, to confirm the timed pause still works and shows a countdown.

---

## Step 8. Tail mode: Surface reports to the Debian head

This tests pairing, enrolment and reporting, which is most of what the product does.

1. On the Surface dashboard: **Settings → This Node**, and set it to tail mode, pointing at your head.
   The head's dashboard address is `https://192.0.2.1:8770` and its report port is `8771`.
2. **Settings → Pairing → Scan**. **Expected:** the head appears in the list with a **Pair** button.
3. Click **Pair**. The button should change to `pairing…` and then something final. Nothing is a
   credential until you approve it.
4. On the **head** (the Debian laptop dashboard), open **Settings → Pairing**. **Expected:** a pending
   request from the Surface with a tick and a cross. Click the **tick**.
5. Back on the Surface, wait up to a minute, then check the head's dashboard.

**Expected:** the Surface appears as a node with your chosen display name, and its services show real
states.

**Record:** the exact text of the pairing button after clicking it, and whether the head listed the
request. This is the area where a Windows-only bug is most likely.

---

## Step 9. Head mode: Surface collects on its own

1. On the Surface: **Settings → This Node**, set it to **head** (serving on, no head paired).
2. Restart the service so the change is clean:

```powershell
schtasks /End /TN "observer-frog"
schtasks /Run /TN "observer-frog"
Start-Sleep 5
```

3. From the Mac, open the Surface dashboard and confirm the node list shows only the Surface.
4. If you want to test receiving from another machine, point one of your Unix tails at the Surface's
   address and pair it the other way round.

**Expected:** the dashboard works as a head, and its own services keep updating.

---

## Step 10. Uninstall, then uninstall again

```powershell
C:\Users\you\AppData\Roaming\observer-frog\observer-frog.exe uninstall
```

**Expected output:** `removed scheduled task observer-frog`, `autostart is off`, and a line naming each
directory it removed.

**Verify:**

```powershell
schtasks /Query /TN "observer-frog"
Get-NetFirewallRule -DisplayName "observer-frog"
Test-Path C:\Users\you\AppData\Roaming\observer-frog
Test-Path C:\Users\you\AppData\Local\observer-frog
```

**Expected:** the first two error with "cannot find", and both paths report `False`.

Run the same uninstall a **second time**.

**Expected:** it does not crash, and says there was nothing to remove. Uninstall must be safe to repeat.

---

## Step 11. Reinstall and keep the data

Reinstall (step 2), change something you would notice (add a service), then:

```powershell
C:\Users\you\AppData\Roaming\observer-frog\observer-frog.exe uninstall --keep-data
```

**Expected:** the task and the firewall rule are gone, but the config and database survive. Verify:

```powershell
Test-Path C:\Users\you\AppData\Roaming\observer-frog\config.toml
Test-Path C:\Users\you\AppData\Local\observer-frog\status.db
```

**Expected:** both `True`.

Reinstall again and confirm the service you added in step 4 is still there.

---

## Step 12. The job-monitor recipe

Optional, but it proves the `.bat` route documented for Windows.

1. Create `C:\Users\you\beat.bat`:

```bat
@echo off
curl -s -X POST http://127.0.0.1:8771/api/beat/probe
```

2. In the dashboard, add a custom **push monitor** with the id `probe` and a window of a few minutes.
3. Run the `.bat` by hand.
4. **Expected:** the card goes `up` with the beat count.

Nothing further needed. Task Scheduler integration is deliberately not part of the product.

---

## What to send me

For each step, just say **pass** or **fail**, and for anything that fails paste:

1. the command you ran,
2. the exact output, including any PowerShell error,
3. what you expected.

Priority order if you run short of time: **step 2** (install), **step 5** (sign-out), **step 6**
(reboot), **step 8** (pairing as tail). Those four are where the real risk is. Steps 9 to 12 are
confirmations of behaviour that is already known to work on the other platforms.

---

## Things that are expected, not bugs

- **SmartScreen warns on the .exe.** It is unsigned. Click More info, then Run anyway.
- **Nothing is reachable until you sign in**, because the task is a logon task. This is a decision, not
  a defect: pause the node on the head rather than expecting silence.
- **The default password warning** on first run, until you change it.
- **`hermes-desktop`, `docker`, `wireguard`, `v2raya` missing from the Windows dropdown.** Correct by
  design; their match strings are not Windows ones.
