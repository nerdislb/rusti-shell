# Real-Seat Login, Locking, and Hardware Validation

This runbook defines the on-site hardware acceptance procedure for the optional
standalone **Umbriel (rusti)** login session and records automated fixture
results separately from actual physical-seat hardware results.

## 1. Approval and Fallback Login Policy

- **Retain the fallback login:** Keep **Umbriel (Noctalia)** intact at the
  greeter, with its session entry, PAM setup, autostarts, and
  `~/.config/umbriel/` unchanged. This means the original session, which may
  be labeled simply **Umbriel** (`Exec=start-umbriel`). Record the actual
  fallback entry and current default before testing; do not assume a label.
- **No default or autologin changes without separate approval:** Never change
  the greeter's default session or enable autologin as part of validation.
  Either change requires explicit, separate approval after real-seat tests pass.
- **Local seat only:** Never start `rusti-session` or `session/umbriel.toml`
  from another desktop, a nested compositor, or an SSH / remote shell.
- **Privacy hygiene:** Keep real-seat screenshots private (never commit or
  publish them). When its watchers are enabled, `cliphist` can persist copies
  across logouts; do not use sensitive material during validation and remove
  test captures afterward.

## 2. Local Recovery Console Precheck

Save your work. Do these checks before the first test login. If already in
Rusti, verify recovery before locking and schedule any fresh login separately.

1. Note the graphical VT and session ID with `loginctl list-sessions` and
   `loginctl show-session ID -p VTNr -p Type -p Seat` (replace `ID`).
   Switch to an unused local VT (e.g. `Ctrl+Alt+F3`), log in as yourself,
   verify `tty` and `loginctl list-sessions`, then **exit the console shell**
   before returning with `Ctrl+Alt+F<number>` for the recorded graphical VT.
   Never leave a logged-in recovery shell unattended. If either login or the
   return fails, stop. A loaded getty unit alone is not proof of recovery.
2. Confirm the recorded fallback is still selectable and unchanged at the
   greeter.
3. Run the local offline session contract check (without `--fixtures-only`, so
   the real `umbriel config validate --json` check runs):
   ```sh
   /usr/bin/python3 -I scripts/check-m4-session.py
   ```
4. Confirm all prerequisites listed in [session/README.md](../session/README.md)
   are installed and executable on the standalone session's trusted `PATH`
   (including `polkit-gnome-authentication-agent-1`, `swaylock`, `swayidle`,
   `grim`, `slurp`, `wl-copy`, `wl-paste`, `cliphist`, `awww-daemon`, `awww`,
   `rustid`, `rustictl`, `rusti-session`, and `rusti-session-action`).
5. If the test login hangs or cannot unlock, try a normal logout first if
   possible. As a last resort, log back into the recovery VT. Check
   `loginctl list-sessions` and `loginctl show-session ID -p Name -p Seat -p Type -p VTNr`.
   Only if the failed graphical session is unambiguous and you accept losing
   unsaved work in it, use `loginctl terminate-session ID` with that ID.
   Never terminate the whole user or the recovery session. Inspect markers
   from the same user's recovery shell (Bash):

   ```bash
   runtime=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}
   for marker in "$runtime"/{wayland-*,umbriel-*.sock,rusti-*.sock}; do
       if [[ -e $marker || -L $marker ]]; then printf '%s\n' "$marker"; fi
   done
   ```

   If markers remain, investigate rather than deleting them or bypassing the
   startup guards. `rusti-lid.lock` is not a blocker. Exit the recovery shell
   and select the original fallback at the greeter.

## 3. Real-Seat Hardware Validation Matrix

Execute in order on a physical seat. **Do not test suspend or lid close until
Test 2 (Manual Lock & PAM Unlock) passes.**

### Test 1 — Greeter Login and Core Shell Health
- **Action:** Log out of the current session normally; select **Umbriel (rusti)**
  at the greeter and sign in.
- **Verify:**
  - Left 36 px bar renders cleanly on every connected display with no clipping
    or horizontal overflow.
  - `rustictl doctor --json` exits `0` with `"ok": true`.
  - `rustictl status --json` reports active daemon, outputs, and zero config or
    CSS errors.
  - Core shortcuts respond: `Mod+Return` (`foot`), `Mod+Ctrl+O` (Control
    Center), `Mod+Space` (launcher), `Mod+Shift+Space` (bar toggle), volume and
    brightness media keys (`XF86Audio*`, `XF86MonBrightness*`).

### Test 2 — Manual Lock, PAM Unlock, and Caffeine Scope
- **Action:**
  1. Verify the configured shortcut and local keyboard layout. Lock via
     `Mod+Ctrl+L` (`swaylock -f`). Confirm all displays lock. Use only your
     local unlock prompt for authentication. Do not deliberately trigger
     failed-login limits: test rejection only under a safe test policy,
     otherwise mark that subtest pending. Verify normal PAM unlock.
  2. Open Control Center (`Mod+Ctrl+O`) and trigger **Lock**
     (`services.lock_command = "swaylock -f"`). Unlock via PAM.
  3. Enable Caffeine if off (`Mod+Ctrl+I`) and confirm `caffeine_active: true` in
     `rustictl status --json` and an active `idle` inhibitor in
     `systemd-inhibit --list`. Verify both manual lock (`Mod+Ctrl+L`) and
     `loginctl lock-session` (exercising `swayidle`'s `lock 'swaylock -f'`
     handler) still lock immediately while Caffeine is active. Unlock after
     each test and restore the previous Caffeine state.
- **Pass criteria:** Lock activates immediately without leaking input to
  windows underneath, unlocks cleanly via PAM, and Caffeine affects only the
  idle timeout (`rusti-session-action idle-lock`). Where safe to test, wrong
  credentials must be rejected. Otherwise record rejection as untested; do
  not claim that result. Stop before suspend if normal lock or unlock fails.

### Test 3 — Lock Before Suspend and Resume
- **Precheck:** Record the original `lid_awake_active` value. Run
  `systemd-inhibit --list` and confirm `swayidle` holds a `WHAT=sleep`,
  `MODE=delay` inhibitor. Stop if missing. Never force suspend.
- **Action:**
  1. Enable `lid-awake` if off (`Mod+Ctrl+Shift+L`) and confirm `lid_awake_active: true`
     in `rustictl status --json`. Then trigger **Suspend** from the Control
     Center (`Mod+Ctrl+O`). Confirm `rustid` releases its own `lid-awake`
     inhibitor before calling `systemd-logind` `Suspend` so manual suspend is
     not blocked.
  2. Wake the machine after it has fully entered sleep, unlock via PAM, and
     confirm `lid_awake_active` remains `false` in `rustictl status --json`
     (it is intentionally not re-acquired automatically after resume).
  3. With `lid_awake_active: false`, run `systemctl suspend` from a terminal
     inside the session. A sleep inhibitor can prevent suspend; **never**
     bypass inhibitors for this test. Wake and unlock via PAM. Check kernel
     sleep/resume logs and suspend counters before and after each attempt;
     a screen blank or a return from a failed sleep is not a pass.
- **Pass criteria:**
  - `swaylock -f` locks **before** sleep on both triggers (no unlocked desktop
    flash on wake).
  - PAM unlock succeeds after resume.
  - Bar clock refreshes immediately after `PrepareForSleep(false)` without
    waiting for the next minute boundary.
  - Audio, Wi-Fi, Bluetooth, backlight, and battery indicators recover cleanly,
    and `rustictl doctor --json` stays `"ok": true`.

### Test 4 — Lid Close and Resume (Normal Policy, Clamshell `lid-awake`, Rapid Race)
- **Precheck:** Confirm the laptop's internal panel connector matches
  `session/rusti-session-action` (`eDP-1`). Check connected connector names in
  Umbriel before testing; if the hardware uses another name (such as `eDP-2` or
  `LVDS-1`), note the discrepancy before relying on `lid-awake`.
- **Action:**
  1. **Normal lid policy (`lid_awake_active: false`, undocked):** With no
     external display connected (and noting AC vs. battery state against host
     `logind.conf`, since `HandleLidSwitchDocked=ignore` or
     `HandleLidSwitchExternalPower=ignore` suppresses lid sleep), close the
     lid. Confirm `systemd-logind` executes the configured host lid policy
     (lock-before-suspend -> sleep). Open the lid and verify locked wake and
     clean PAM unlock.
  2. **Clamshell / `lid-awake` (`Mod+Ctrl+Shift+L`):** Confirm
     `lid_awake_active: true` in `rustictl status --json` and
     `handle-lid-switch:sleep` in `systemd-inhibit --list`.
     - Unlocked check: close the lid (ideally with an external monitor
       attached) -> confirm the host stays awake and only the internal panel
       (`eDP-1`) powers off (`dpms-off`). Open the lid -> confirm `eDP-1`
       powers back on (`dpms-on`).
     - Locked check: press `Mod+Ctrl+L` to lock first, close the lid, wait 2 s,
       and reopen the lid -> confirm `eDP-1` powers back on while the session
       remains **locked** (opening the lid never unlocks).
     - Note: `lid-open` always requests `dpms-on` even if `lid-awake` was
       released while the lid was closed.
  3. **Rapid close/open race:** With `lid_awake_active: true`, close the lid
     and reopen it within 1–2 seconds. Verify the panel comes back on.
     `flock` serializes calls but does not guarantee event arrival order.
  4. Disable `lid-awake` if active. Verify the inhibitor disappears from
     `systemd-inhibit --list`, then restore the setting recorded before Test 3
     with the lid open.
- **Pass criteria:** Normal undocked lid sleep locks before suspend;
  `lid-awake` keeps only the internal panel off while closed, never unlocks a
  locked session, and reliably restores panel power on open even under quick
  close/open cycles.

### Test 5 — Polkit Authentication Agent
- **Precheck:** Confirm `polkit-gnome-authentication-agent-1` is running for
  the user (`pgrep -u "$(id -u)" -f polkit-gnome-authentication-agent-1`).
  Note that `pkexec` is a separate package not checked by `rusti-session`
  preflight and may prompt for an admin/root password depending on host Polkit
  policy.
- **Action:**
  1. Verify `/usr/bin/true` is the trusted system executable. Run
     `pkexec --disable-internal-agent /usr/bin/true` (no terminal fallback). Press
     **Cancel** in the authentication dialog and confirm clean non-zero exit
     without hanging.
  2. Run `pkexec --disable-internal-agent /usr/bin/true` again -> authenticate and
     confirm exit `0`.
- **Pass criteria:** Graphical Polkit dialog appears visibly above windows,
  receives keyboard focus, handles both cancellation and authentication
  cleanly, and dismisses without leaving broken focus or ghost surfaces.

A cached authorization or a policy denial without a dialog does not test the
agent. Mark this pending rather than changing policy or clearing credentials.

### Test 6 — Screenshots (Full Desktop, Region, and Cancellation)
- **Action:**
  1. Save any needed clipboard data and clear sensitive content from **all**
     displays. Use disposable test data. Press `Shift+Print`
     (`rusti-session-action screenshot`) -> verify
     `wl-paste --list-types` contains `image/png` and inspect the captured
     desktop image locally.
  2. Press `Print` (or `Mod+Ctrl+Alt+C`, `rusti-session-action region`) ->
     select a region with `slurp` -> verify `image/png` is on the clipboard and
     matches the selected region.
  3. Copy known plain text (`printf 'keep-me' | wl-copy`), press `Print`, then
     press `Esc` in `slurp` to cancel -> verify `wl-paste` still returns
     `keep-me` and `ls "$XDG_RUNTIME_DIR"/rusti-{shot,card}.*` finds no leftover files.
  4. Clear only test data still on the clipboard (`wl-copy --clear`). If
     history recording was enabled, remove only the
     test capture entries via `cliphist list` + `cliphist delete` (avoid
     `cliphist wipe` if you share `cliphist` history with **Umbriel
     (Noctalia)**). Never commit real screenshots.

### Test 7 — External Displays and Hotplug
- **Action:**
  1. While logged in, plug in an external display (HDMI or USB-C DisplayPort).
     Confirm Umbriel configures the new output, `rustid` creates a matching
     36 px left bar on it, and `Ctrl+Alt+Tab` cycles focus. Compare
     `umbriel outputs --json` and `umbriel layers --json` with the physical
     arrangement. Test moving a disposable workspace and moving it back:
     use `Mod+Shift+Alt+Left`/`Right` horizontally. For vertical layouts use
     `umbriel msg workspace-move-to-output-up` and
     `umbriel msg workspace-move-to-output-down`. Check the pointer crosses the shared edge in both directions.
  2. Open Control Center or Launcher on the external display, then unplug it ->
     confirm open popups dismiss cleanly, the removed output's bar is destroyed
     without crashing `rustid`, and the remaining output's bar stays 36 px wide.
  3. Reconnect the external display (second hotplug cycle) and verify
     `rustictl doctor --json` remains `"ok": true` with zero `Gtk-WARNING`s in
     session logs attributable to that cycle. Check the wallpaper separately:
     a black background in `awww query` does not mean the display is off.

### Test 8 — Clean Logout and Fallback Login Re-Verification
- **Action:** Press `Mod+Ctrl+Alt+Escape` and confirm logout in Umbriel.
- **Verify:**
  - From the recovery VT after logout, check for leftover processes from the
    failed or logged-out test session only. Expect no lingering `rustid`,
    `swayidle`, or stale
    `$XDG_RUNTIME_DIR/{wayland-*,umbriel-*.sock,rusti-*.sock}` sockets.
  - Exit the recovery shell. Sign back into the original fallback, confirm it works and
    verify the recorded greeter defaults and autologin policy have not changed.

## 4. Mandatory Lid and Suspend Recheck Triggers

Whenever any change lands in the areas below, **re-run Tests 2, 3, and 4**
(lock, lock-before-suspend, lid close/resume, `lid-awake`, and rapid close/open)
on physical hardware before relying on the updated build:

| Changed Area | Why a physical recheck is required |
| --- | --- |
| `session/rusti-session`, `session/rusti-session-action`, `session/umbriel.toml`, `session/umbriel-rusti.desktop` | Directly governs `swayidle`, `swaylock`, `flock` lid hooks, and `dpms-off`/`dpms-on` ordering |
| `crates/rusti-services/src/logind.rs`, `power.rs`, `backlight.rs`, `lib.rs` | Manages FD-backed `caffeine`/`lid-awake` inhibitors, `PrepareForSleep`, suspend inhibitor release, and resume refresh |
| `crates/rusti-ui/src/app.rs`, `popup.rs` | Dispatches `ResumedFromSleep`, Control Center Lock/Suspend/Lid-Awake toggles, and monitor hotplug teardown |
| `crates/rusti-core/src/config.rs`, `control.rs`, `config/config.toml` (`services.lock_command`) or host `umbriel` / `swayidle` / `swaylock` / `systemd` updates | Changes default `lock_command`, `caffeine_active`/`lid_awake_active` status reporting, compositor lid events, or logind sleep delay timing |

## 5. Validation Results

Automated fixture results and physical-seat hardware results are strictly
separated. Fixture passes never count as real-hardware sign-off.

### Section A — Automated Offline Fixture Results (CI)

Verified offline without a physical seat, real compositor, PAM, or hardware lid
switches:

| Suite | Command | Result | Scope & Explicit Limits |
| --- | --- | --- | --- |
| Session contract fixtures | `/usr/bin/python3 -I scripts/check-m4-session.py --fixtures-only` | PASS | Verifies desktop entry, `umbriel.toml` `swayidle`/keybinds/lid hooks, local-seat/nested/remote/X11 startup guards, `flock` lid-close/open race ordering, caffeine idle-only scope, screenshot/region/cancel, and bounded timeouts. **Skips real `umbriel config validate` and never tests PAM, real logind sleep, real DPMS, Polkit, or hotplug.** |
| Offline AI widget fixtures | `/usr/bin/python3 -I scripts/check-ai-usage.py` | PASS | Offline producer formatting and privacy checks only. |
| Workspace Rust test suite | `cargo test --workspace --locked` | PASS | Unit & private-D-Bus tests (including mock `logind` inhibitors and `PrepareForSleep`). Does not exercise host PAM, kernel lid switches, or physical displays. |

### Hardware testing

Pre-release checks on one laptop covered login, lock and unlock, suspend, lid behavior, authentication prompts, screenshot cancellation and logout. External displays and hotplug remain unverified. Repeat the checks locally for your own hardware and keep a working fallback session.
