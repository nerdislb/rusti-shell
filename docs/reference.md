# Rusti reference

[Back to Rusti](../README.md)

[Features and commands](#features-and-commands) · [Continuous integration](#continuous-integration) · [Quick diagnostics](#quick-diagnostics) · [Optional standalone login](#optional-standalone-login) · [Ember Slim](#ember-slim) · [Shell animations](#shell-animations) · [Panel blur and AI usage](#panel-blur-and-ai-usage) · [System updates (Arch Linux and CachyOS)](#system-updates-arch-linux-and-cachyos) · [Custom bar widgets](#custom-bar-widgets) · [Umbriel colors](#umbriel-colors) · [Launcher (Palette B)](#launcher-palette-b) · [Control Center](#control-center) · [Wi-Fi and Bluetooth](#wi-fi-and-bluetooth) · [Displays & Docking](#displays--docking) · [Optional laptop controls](#optional-laptop-controls) · [Notifications](#notifications) · [Coding agents](#coding-agents) · [Screenshots and recordings](#screenshots-and-recordings) · [Workspace](#workspace) · [Runtime and test dependencies](#runtime-and-test-dependencies) · [Isolated Dev Harness and Acceptance Gates](#isolated-dev-harness-and-acceptance-gates)

See [Rusti Desk](desk.md) for the on-demand workspace, quick actions and local version management.

## Features and commands

- **Left vertical bar (`rustid`, `namespace = "rusti-bar"`):** Per-monitor left layer-shell bar with exact 36 px logical width, 36 px exclusive zone (verified stable across dock focus changes and collapsed/expanded end groups), and full output height. Includes a minute-aligned `EB Garamond` vertical clock (with `systemd-logind` `PrepareForSleep` resume refresh and click-to-open calendar popup), per-output Umbriel workspace indicators (click + scroll), a pinned + running application dock (right-click context menu for pinning, unpinning and reordering, vertical drag-to-reorder persisted in `$XDG_STATE_HOME/rusti/dock-pins.json`, and a compact window count badge + left-click window picker for apps with multiple live windows; see [live window previews](#live-window-previews)), collapsible `group:tray` and `group:system` (`lid-awake` pill + pausable CPU/RAM readout) end groups, and compact Wi-Fi / Bluetooth / Audio / Battery status icons.
- **System services (`rusti-services`):** Event-driven PipeWire/PulseAudio backend (`pactl subscribe` + sink switcher), UPower battery, NetworkManager Wi-Fi, BlueZ Bluetooth, MPRIS2 media player discovery/control, `org.kde.StatusNotifierWatcher` + `com.canonical.dbusmenu` system tray (with bounded ARGB32 pixmap validation and `NameOwnerChanged` crash eviction), `/sys/class/backlight` + `logind` brightness control, pausable `/proc` CPU/RAM metrics, and `systemd-logind` FD-backed Caffeine (`idle`) and Lid-Awake (`handle-lid-switch:sleep`) inhibitors.
- **Control Center, Calendar & Click-Through OSD:** Lazy layer-shell `rusti-popup` surfaces anchored beside the bar (`x = bar_width + 10 = 46 px`, `exclusive_zone = -1`) over a full-output transparent `rusti-popup-backdrop` for click-outside dismissal, plus a click-through `rusti-osd` pill that auto-hides after `osd_timeout_ms`.
- **iCloud calendar (optional, read-only):** `scripts/rusti-icloud setup` in a private local terminal discovers event calendars via CalDAV. Choose up to 32 by number (`1,3,5` or `all`). Blank cancels. A failed calendar can be deselected at the next prompt before saving. Requires system Python with PyGObject, ICalGLib 4.0, defusedxml, time zone data, `secret-tool` and an unlocked Secret Service. Use two-factor authentication and a new app-specific password from [Apple](https://account.apple.com/), never the account password. Type it directly to avoid clipboard history. The helper keeps the account, app password and selected calendar names and URLs in the keyring, not in Rusti settings or command arguments. The helper only uses PROPFIND and REPORT; the credential itself is not restricted to read-only by Rusti. No uploads, cloud alarms or changes to local reminders.
  - Use `scripts/rusti-icloud select` to replace the saved selection without re-entering the password (`[x]` marks current calendars). When more than one calendar is linked, click **iCloud ▾** to temporarily filter events and day marks in the open popup. Reopening shows the complete selection again. Filters do not change the stored snapshot or the server.
  - Run `scripts/rusti-icloud sync` and reopen the clock for a manual CLI refresh. Rusti reads a separate unencrypted snapshot of calendar names, titles, dates/times and last successful refresh (`$XDG_STATE_HOME/rusti/icloud/agenda.json`, default `~/.local/state/rusti/icloud/`, private directory 0700, file 0600). Dates with events are marked. Up to 32 entries are shown per day. Timed entries use local time; all-day dates stay fixed.
  - To enable the **Refresh** button, install `scripts/rusti-icloud` as an executable at a trusted absolute path and set `icloud_helper` in `[calendar]` (see `config/config.toml`). Only the literal argument `sync` is passed. Optional `auto_sync = true` uses the existing clock tick to check for an update every 30 minutes while Rusti runs, including catch-up on startup and resume. Requires a valid snapshot; after first setup open the calendar. No extra daemon. A locked keyring may prompt for unlocking. Failed attempts retain the previous snapshot and delay automatic retry for 30 minutes. Manual Refresh updates the open view and keeps filters when the source list matches.
  - Matching colored dots identify calendar sources by selection order. Optional `show_next = true` displays the next future start and title on clock hover across all linked calendars, independent of popup filters. This can reveal titles during screen sharing. Both options default to false. To disconnect, first disable the options and remove the helper setting, reload and let any ongoing sync finish.
  - The request covers 31 days back to 93 days ahead from midnight UTC (end exclusive). Requires server-expanded instances; unsupported series, unknown time zones, malformed or oversized reports (4 MiB, 3,000 events) can prevent refresh. Alarms and unrelated metadata are not imported. If only some items are readable, `setup` and `select` ask before replacing the local view with an incomplete snapshot (marked ⚠). Press Enter to decline. `sync` never accepts partial results. The previous snapshot remains visible on failure. To finish disconnecting, revoke the app-specific password at Apple, clear the local keyring entry with `secret-tool clear application rusti purpose icloud-calendar-v1`, remove that snapshot and reopen the calendar. Offline tests: `/usr/bin/python3 -I scripts/check-icloud.py`.
- **Local reminders:** Click the clock, pick a date, enter a local 24-hour time (`HH:MM`) and a short message, then press Enter or **+**. Marked days have reminders or calendar events; select one and click **×** to delete a local reminder. Up to 64 one-shot reminders (100 characters each) are stored as private, unencrypted JSON in `$XDG_STATE_HOME/rusti/reminders.json` (default `~/.local/state/rusti/`, mode 0600). Times are fixed instants, displayed in the current time zone; ambiguous or skipped local times are rejected. Rusti checks on its existing clock tick, startup and resume. It does not wake the machine. Missed reminders go through normal notification history, DND, fullscreen and app mute rules when Rusti notifications are available. A crash between delivery and saving can repeat a reminder on restart.
- **CLI control (`rustictl`):** Talks to `rustid` over `$RUSTI_CONTROL_SOCKET` (default `$XDG_RUNTIME_DIR/rusti-$WAYLAND_DISPLAY.sock`):
  - `rustictl toggle launcher [--mode apps|windows|clipboard|wallpaper|calc|emoji|projects|actions|notes]`
  - `rustictl toggle bar | overview | control-center | caffeine | lid-awake | dnd`
  - `rustictl notification invoke-latest | dismiss-latest | clear`
  - `rustictl osd volume-up | volume-down | volume-mute | mic-mute | brightness-up | brightness-down`
  - `rustictl capture region | screen | record-region | record-screen | record-stop`
  - `rustictl widget set ID JSON`
  - `rustictl theme export`
  - `rustictl wallpaper next | favorite PATH`
  - `rustictl reload`
  - `rustictl status [--json]`
  - `rustictl doctor [--json]`
  - `rustictl quit`
- **Live configuration reload:** `config/config.toml`, `config/theme.toml`, and `config/style.css` reload live via filesystem watching and `rustictl reload`, preserving the last valid state on malformed TOML or CSS.
- **Isolated dev & acceptance harnesses:** `scripts/dev-nested.sh`, `scripts/check-m1.sh`, `scripts/check-m2.sh`, `scripts/check-m3a.sh`, and `scripts/mock-tray-mpris.py` isolate the Umbriel 1.0 Wayland display, private session D-Bus (`StatusNotifierWatcher`/MPRIS2), and `XDG_{RUNTIME,CACHE,STATE,CONFIG}_HOME` directories without touching the live desktop display or `~/.config/umbriel/config.toml` (`scripts/check-m2.sh` also isolates audio via a self-contained stub `pactl` so live PipeWire audio is never touched). System-level services (`systemd-logind`, NetworkManager, BlueZ, UPower, and sysfs backlight) still use the host system bus and sysfs.

## Workspace overview

Click the overview icon below the workspace numbers, search for **Workspace
Overview** or **Übersicht** in the launcher, or run `rustictl toggle overview`.
Drag a window onto another workspace, or press Escape to leave the overview.
Umbriel handles the live views and drag directly, including windows with identical
titles. Rusti never moves a window by first changing keyboard focus. The
`overview_open` field in `rustictl status --json` reflects Umbriel's state.

The [preview policy](#live-window-previews) applies to Rusti's overview controls.
When permission is lost, Rusti asks Umbriel to close an overview opened through
Rusti. Ending Focus or a screen share does not reopen it. The compositor's
own shortcut (Super+O in the example session) operates independently of
Rusti's checks. For a shortcut with the same checks, bind
`spawn rustictl toggle overview` instead. Close the overview before recording
directly through Wayland.

After a release build, run
`RUSTI_CHECK_OVERVIEW=1 python3 -I scripts/check-geometry-motion.py --previews`.
This uses an isolated 720p display to check the Ink corners, opening from the
bar, launcher and CLI, dragging an unfocused window, and privacy changes.

## Live window previews

Hover over a running dock app for up to three live thumbnails. Click an app with
several windows to see the scrollable picker with titles and workspaces. In
the window switcher (`rustictl toggle launcher --mode windows`, Alt+Tab in
`session/umbriel.toml`), use the arrow keys to select a preview and Enter to
focus that window. Set `live_previews = false` under `[dock]` and run `rustictl reload`
to disable all three preview surfaces. The default is enabled.

Window IDs come from Umbriel IPC and match Wayland foreign toplevel identifiers
exactly. Rusti only requests that window's image. It requires the foreign
toplevel list, toplevel image source, image copy capture and Umbriel capture
scale protocols. The last one is defined in
`crates/rusti-umbriel/protocols/umbriel-capture-scale-v1.xml` (Umbriel, MIT).
It requests a quarter of the native width and height, limits each buffer to
2,097,152 pixels and requests at most four frames per second per thumbnail.
Rusti allows up to eight preview connections in total, including workers that
are still shutting down. Each requests one frame at a time and reuses the
shared buffer until its size or format changes. Only the first frame times
out. An unchanged window can stay idle. Hidden and off-screen thumbnails
release their sessions. Rusti writes no preview images to disk.

Private profiles, manual Focus, a running Rusti recording or a detected
PipeWire screen share suppress window images. Rusti also requires an initial
PipeWire snapshot and an active session that login1 reports as unlocked.
Losing either source closes the previews. The window switcher releases its
preview on keyboard focus loss. Closed or superseded requests cannot paint
a new selection. The UI can still show text such as window titles.
Protected windows, unsupported formats, missing protocols or failed captures
retain text controls. There is no full-screen capture fallback.
`rustictl status --json` reports the policy as
`desktop.window_previews_allowed`. This indicates permission, not an active stream.

**Before recording directly through Wayland**, run `rustictl focus on` or
disable previews. A recorder such as wf-recorder can capture visible
thumbnails without a PipeWire screen-share signal. Some lockers also omit
login1 notifications. Window titles may remain visible in text mode.

After a release build, run
`python3 -I scripts/check-geometry-motion.py --previews` on a machine with
Umbriel, grim, xkbcli, Python GTK4 and Pillow. It uses synthetic clients, a
private compositor, a private bus, a stand-in recorder and simulated PipeWire
and login1 state. Set `RUSTI_CHECK_SHOTS` to an output directory to save
three example screenshots from this test only.

Optional checks use the same command with the following environment settings.
Run the lock and 4K checks separately.

- `RUSTI_CHECK_LOCK=1` exercises the private compositor's session lock on all
  three surfaces without a login1 signal.
- `RUSTI_PREVIEW_STRESS=1` checks 100 changes between identically titled
  windows, closes the selected one and measures resources across 200 cycles.
- `RUSTI_CHECK_RECORDER=/absolute/path/to/wf-recorder` uses ffmpeg to inspect
  synthetic frames recorded with and without manual Focus.
- `RUSTI_CHECK_4K=1` checks a static 4K source, a resize and eight simultaneous
  streams. Build the probe first with
  `cargo build --locked --release -p rusti-umbriel --example preview-load`.

## Continuous integration

GitHub Actions runs on pushes and pull requests. The Ubuntu 26.04 runner
provides GTK 4.16 or newer. CI checks formatting, Clippy, workspace tests,
the offline AI widget, staged install/rollback checks (`scripts/check-install-rollback.py`)
and session fixtures. It needs no personal credentials,
desktop session or hardware. D-Bus tests start private buses.

To repeat the session subset, run `/usr/bin/python3 -I scripts/check-m4-session.py --fixtures-only`.
This explicitly skips just the real Umbriel configuration validator. Run the
same command without `--fixtures-only` on a machine with Umbriel installed.
The private compositor checks below, a real login, lock and suspend tests
are separate from CI.

## Quick diagnostics

Run `rustictl doctor` in the session, or use `rustictl --socket PATH doctor`.
It only requests status. It checks for a responding daemon, at least one bar
output, no reported configuration or CSS error, and an available notification
service. Do Not Disturb is not a failure. This does not test hardware, lock or
suspend. The Linux client shares a five-second timeout across connection,
write and reply.

`doctor --json` prints `{"ok":true,"checks":{"daemon":"ok","outputs":"ok","config":"ok","notifications":"ok"}}`
when healthy. Exit code 1 means at least one check failed. Without a usable
status reply only the daemon check is present. Both formats omit paths, output
names and raw error messages. Use `rustictl status` locally for details.
Invalid arguments are CLI usage errors (exit 2), not diagnostic reports.

## Optional standalone login

See [session/README.md](../session/README.md) for the additional greeter entry, prerequisites, key bindings and on-site checks, and [docs/real-seat-validation.md](real-seat-validation.md) for the physical-seat validation checklist, lid/suspend recheck triggers, and separate hardware results log. For offline validation, run `/usr/bin/python3 -I scripts/check-m4-session.py`. Without Umbriel, add `--fixtures-only` to skip the compositor's configuration validator. Never start the standalone session from an existing desktop or a remote shell.

### Mist & Ink overlays and lock screen

Volume and brightness use the shell accent. Muting keeps the volume overlay the same size and switches the icon to amber. “Mic unmuted” describes the switch, not an active recording. To use the built-in panel on older profiles, remove the old `.rusti-osd` styling block from the local `style.css` if it still sets a 999px radius.

[The optional swaylock preset](../config/swaylock.conf) uses a dark solid background and a compact ring, without a wallpaper reader or a second locker. For swaylock 1.8.6, copy it to `$XDG_CONFIG_HOME/swaylock/config` (normally `~/.config/swaylock/config`) only if you have no existing configuration. This is a per-user style for **all** default swaylock invocations. Remove that copy to undo it. Keep `swaylock -f`, PAM and the session hooks unchanged. Test the preset and readiness signal on a disposable output with `python3 -I scripts/check-swaylock.py`; this does not verify login or password authentication.

## Ember Slim

Choose **Control Center → Settings → Bar & Dock → Ember Slim · 44 px** and apply.
By default the dock reserves 54 logical pixels, including 10 pixels below the cards.
Opening a card keeps the work area fixed. Click outside it or press Escape to
close it. Turning the switch off restores the left bar, its width and its icon
size. The two size controls appear only when the left bar is selected.

Enable **Auto-hide dock** in the same section and choose **Apply** to give
windows all 54 pixels back. The dock overlays windows even when visible.
It fades out two seconds after the pointer leaves. Move to the bottom
edge of that display to bring it back. The last logical pixel detects the
pointer. Open menus, keyboard navigation and active capture indicators
keep the dock visible. Turning off Auto-hide restores the reservation.

Open **Workspaces** to choose **Scrolling**, **Dwindle**, **Master** or
**Stacking** for the focused workspace. Stacking lets windows overlap
and move freely. In the other three layouts, click **Active window** to
float or tile just that window (Super + T in the Rusti session). The
workspace icon follows the layout and highlights floating windows. Hover
for the mode name. Focus timers and urgent alerts have icon priority.

On narrow outputs the app strip scrolls within the remaining space. If needed,
the player drops its title, then its skip buttons. While a larger card is open,
some neighbors can temporarily step aside. Capture indicators stay visible.
Entering true fullscreen closes the card on that display and releases the
keyboard. Maximizing a window leaves the dock alone. Calendar, Control Center,
history, app search and the agent list expand on the display where you clicked.
Click a neighboring card's menu button to switch in one click. A click outside
the cards dismisses the panel. Disconnecting its display also dismisses it. The desktop overview is managed
by Umbriel and keeps its own transition.

Locking the session, beginning a screen share or starting a recording closes
open cards and panels immediately. Reopening a panel while presenting is
intentional and its contents can be visible to viewers.

From the Control Center, press F6 to focus the dock. Use Tab or the arrow keys
to move between buttons and Enter to open a card. Escape returns to the dock.
This also works for pages opened from a card. For example, Escape from the
calendar returns to the clock and Escape from app search returns to Desk.
Press Escape again to leave keyboard navigation. Clicking inside an open card
ends keyboard navigation but keeps Escape available to close the card.
Use Enter or Space repeatedly on playback controls, Focus, mute or the radio
switches. Tab and Shift+Tab reach the volume and brightness sliders. Use the
arrow keys to adjust a selected slider.

- Use **Super + Space**, the fixed magnifier beside the pinned apps or **Search**
  in the grid to open the same search panel. **Apps** lists open
  windows below shortcuts for search and Rusti Desk. The list grows to five
  windows before scrolling. **Notifications** opens notification history.
  The standard Updates widget stays at the left of the bottom row.
  Tray icons and other tools such as Lid Awake, Caffeine and Agents scroll
  separately. Scroll across the pinned apps
  when they exceed the available width. Drag horizontally to reorder pins.
- The workspace card shows up to five marks. The longer mark is the active
  workspace. With more than five, a sliding marker shows the position across
  the whole list. Hover for the number, name, window count and urgent spaces.
  The card normally uses 88 px. On a crowded screen it can narrow to 60 px,
  prioritizing alerts and Focus. Open it with F6 navigation or press Tab
  after clicking it to start at the current workspace.
  Click to see names and up to three app icons per row, switch workspaces
  or open **Overview** or **Manage spaces**. The list scrolls after four
  rows. Scrolling over the compact card keeps the current workspace.
  A question mark and count appear when an agent needs help. An error
  icon appears for failures if nobody is waiting. During Focus the timer
  stays visible. The tooltip and accessible name include the alert.
  A thin ring around the icon shows the fraction of timed Focus remaining.
  Its timer stops while the ring is hidden and resumes from the deadline.
- The system module adds a CPU and memory card next to AI limits. Select it
  to view up to 60 seconds of system-wide readings since the card became
  visible. CPU shows busy time across all cores. Memory shows total minus
  available RAM. At 95% CPU or 90% memory the relevant meter turns amber.
  Missing readings use a dash. On narrow screens the two rings remain visible
  and their values are available in the tooltip and expanded card.
  **Details** opens the full System Monitor with storage, graphics and
  network readings.
- The player appears for playing or paused MPRIS sessions. Time appears when
  the player reports both position and length. The progress bar is read-only.
  The compact playback buttons accept clicks across the full dock height.
  Local artwork from the allowed cover cache paths tints both views. The
  tint clears on a track change. Rusti never downloads artwork.
- Active capture indicators follow the privacy service. They identify devices in
  use. The microphone action mutes the default input. A local recording has a
  separate stop control.
- Select the status icons for quick controls or the clock for the calendar.
  Wi-Fi and Bluetooth each show On, Off or Unavailable. Quick controls
  also show the battery percentage and, when available, the estimated time
  left or time to full charge.
  With `calendar.show_next`, the clock shows minutes until the next visible
  timed event starting within 15 minutes. No title is printed on the dock.
  The countdown hides during Focus, private profiles, screen sharing and
  capture, when privacy is unknown or when agenda data is over an hour old.
  **Settings**, **Displays** and **Session** open their pages directly.
  Session shows lock, sleep, log out, restart and power off options.
  **Control Center** expands quick controls. Right-click the status icons
  to open the full Control Center directly. The calendar
  takes the clock’s place. History, app search and widget details grow from
  the apps card. Agent search opens from Workspaces or the configured
  Agents button in Apps. The neighboring cards
  move with them and keep the same bottom edge. App search uses the
  dock on the focused monitor when invoked by shortcut, waking an
  auto-hidden dock. With the dock manually hidden, in fullscreen or
  with the sidebar, it uses the centered layout.
  Right-click menus, window pickers and tray menus unfold from their icon.
  They retain the desktop’s native menu dismissal. All of these transitions
  respect the animation setting.
  Days with events have a dot. The selected day uses the active accent.
- The [AI usage widget](ai-usage.md) shows remaining capacity as rings
  when placed in the bar with its default click action. Open the rings to
  see the individual limits and reset times.
- With a weather location configured, the dock shows current conditions
  and temperature. Open it for six hourly temperatures and precipitation
  probabilities in the forecast location's time, plus a four-day outlook.
  Before rain, the compact card shows a percentage when one of the next
  two hourly periods has at least a 60% precipitation chance and a rain
  or shower forecast. Snow alone does not trigger a rain hint.
  Rusti checks every 30 minutes. While waiting for fresh data, a tilde
  marks cached temperatures, the card shows their age, and rain hints
  stop. After one hour without a successful check, the forecast disappears.
  Day labels follow the forecast location, including after sleep.

Existing files default to the left bar. Use the following keys inside the
existing bar table to configure the dock manually.

```toml
[bar]
layout = "ember-slim"
auto_hide = false
# Optional example only. Leave commented to disable network weather.
# weather = { city = "London", latitude = 51.51, longitude = -0.13 }
```

With a forecast point configured, the dock uses curl to request a four-day
forecast from [Open-Meteo](https://open-meteo.com/en/docs) when built and then
every 30 minutes. The request includes latitude and longitude rounded to two
decimals. The label stays local. There is no automatic location lookup.
Set `layout = "left"` to restore the previous layout.

After a release build, run `python3 scripts/check-ember.py --output /path/to/evidence`
in the development environment. Repeat with `--reduced` for motion disabled.
Add `--narrow` for an 800 × 1080 output or `--hidpi` for 1920 × 1080 at
200% scaling. Run separately with `--auto-hide` to check the activation
edge, keyboard and pointer access, floating, workspace layouts and window
geometry with and without a reserved area. The checks use a private headless
Umbriel session, agent feed, audio and brightness fixtures, message bus and
player. They exercise fullscreen and the round trip through the left layout.

## Shell animations

Rusti animates the Control Center and its pages, calendar, launcher, wallpaper
previews, notification cards, dock and on-screen indicators. Popups release
input as soon as they close. The panel slides back to the left, the launcher
sinks slightly, the calendar fades and the volume or brightness indicator
slides down. These exits take 80% of the configured duration (120 ms by
default). Compositor window animations are independent.

```toml
[animations]
enabled = true
duration_ms = 150 # 100–200
intensity = 100   # 0–100
```

These are the defaults. Adjust `intensity` for travel, icon zoom and entry opacity;
set it to `0` or set `enabled = false` to turn effects off. Rusti also respects
GTK's animation preference. Apply changes with `rustictl reload`.

For Ember cards and menus, intensity 1–50 places the surface at its final
size and fades in its contents. At 51–100, the surface grows from the dock.
Press the same opener twice in quick succession to reverse the opening.

In Ember Slim, pointing at a dock icon lifts its glyph inside a fixed button.
Pressing it gives a short, downward response. Workspace and track names slide
in only when their text changes. A short reversal uses less time than a full
card opening. The hourly curve draws from left to right when the forecast
opens. AI rings move between valid readings for the same provider and time
window. The numbers always show the latest reading immediately. There is no
idle animation. With animations disabled these changes take effect at once.

## Panel blur and AI usage

On GTK 4.24+ Rusti requests background blur on the bar, Control Center,
calendar, launcher, OSD, Ember cards and their menus, and notification cards while leaving the transparent
dismissal backdrop unblurred. Umbriel must support background effects; the
bar's `opacity` and panel alpha control the tint. To keep plain transparency on
these versions, override the relevant selector in `style.css` (for example
`.rusti-bar .bar-root, .rusti-popup, .rusti-launcher .palette { backdrop-filter: none; }`).

On the left bar the optional [AI usage widget](ai-usage.md) shows a provider and the
percentage used, with a summary on hover and an expandable dashboard on click
(showing provider usage, time windows, local reset times and optional quota
warnings). It uses an existing `ai-usagebar` installation and is off until
configured.

## System updates (Arch Linux and CachyOS)

With Python 3.13+, `pacman-contrib` and `fakeroot` installed, run
`./scripts/rusti-updates --once` as your regular user to check the configured
pacman repositories. The helper uses `checkupdates` with a separate database
in `~/.cache/rusti-updates`. It never installs packages. By default it checks
only repositories.
The check uses a clean environment and does not inherit shell proxy settings.

Add `"widget:updates"` to the bar's `end` list and append this table to
`config.toml`, using the absolute path to the executable:

```toml
[widgets.updates]
command = ["/absolute/path/to/scripts/rusti-updates"]
stream = true
# Optional: show an interactive Update button (example for Foot).
# on_update = ["/usr/bin/foot", "--hold", "/usr/bin/sudo", "/usr/bin/pacman", "-Syu"]
```

To include AUR packages with `yay` installed, use this **instead**:

```toml
[widgets.updates]
command = ["/absolute/path/to/scripts/rusti-updates", "--aur"]
stream = true
on_update = ["/usr/bin/foot", "--hold", "/usr/bin/yay", "-Syu"]
```

This also runs `yay -Qua --color never` on each check, which can send foreign
package names to the AUR. The header counts each source separately. `AUR/`
marks foreign rows; if one source fails, the other can still show updates
alongside an unavailable notice. The button starts `yay -Syu` as your user.
Review AUR build files and prompts in Foot. Neither example covers Flatpak.

With the streaming widget above and no custom click command, Ember Slim
also shows an update icon immediately to the left of Search. A badge shows
the available count or a question mark if the check failed. The plain icon
means up to date. On crowded screens use **Apps → Updates**. Both buttons
open the same details without installing anything.

The widget checks at startup and hourly. `0` means no updates in the selected sources;
`?` means the check failed and will retry in 15 minutes. Hover for the exact
count and check time. Click a positive count for an alphabetical table of up to
16 packages, with installed and available versions. Hover over a cell to read
its value if clipped. Choose **Refresh** to check immediately, including from
`0` or `?`. This refreshes only the widget's separate database, never installs
packages and does not open a terminal. The previous list stays visible while
checking. A silent helper allows retry after 150 seconds.

Set `on_update` to add **Update** to the table. It starts the configured
terminal only on an explicit click. The first example runs `sudo pacman -Syu` for
**all** repository updates, not just the preview. Review the transaction and
confirm in the terminal. Close the terminal when done to refresh the count,
even after cancellation. Use a foreground terminal process: Rusti disables the
button while that process runs and never times it out. Use an absolute executable
and trusted arguments; no package names or widget data are passed to it. Only
`[widgets.updates]` with `stream = true` and no `on_click` accepts this action.
Run `/usr/bin/python3 -I scripts/check-updates.py` for offline tests.

## Optional extensions

Open **Control Center → Customize (pencil) → Widgets**. Enable the bar and
desktop separately. The [extension guide](extensions.md) covers the optional
local catalog, Desk task counts, privacy rules, placement limits and examples.
The controls below still manage the original bar widgets and their commands.

## Custom bar widgets

Add `"widget:inbox"` to `start`, `center`, `end` or a group’s `modules` in `config.toml`. Add this table at the end of the file:

```toml
[widgets.inbox]
# Optional, trusted argv only:
# on_click = ["my-inbox", "--open"]
# on_scroll_up = ["my-inbox", "--previous"]
# on_scroll_down = ["my-inbox", "--next"]
```

In the **isolated session**, run:

```sh
rustictl reload
rustictl widget set inbox '{"text":"3","icon":"mail-unread-symbolic","tooltip":"Unread","class":"new"}'
rustictl widget set inbox '{"visible":false}'
```

Every update replaces the previous value. The pill starts hidden; show it with text, a themed icon name or an integer `percent` (0–100). `visible` defaults to true. Updates may also include a bounded, data-only `panel` object (`title`, optional `subtitle`, `state`, `warning`, and `sections` with `meters`) that opens in an anchored dashboard popup when clicked and no `on_click` command is configured. Use `.widget-inbox` and `.state-new` in CSS. Text is plain, single line, up to 256 UTF-8 bytes; the tooltip allows 1024 bytes. Use short labels: the bar ellipsizes long values. IDs and state names take 1–64 ASCII letters, digits, underscores or hyphens. Icon names also allow dots, up to 128 bytes; no file paths. Unknown fields, malformed objects and command fields in updates are rejected. Widget data is not persisted or included in status. Avoid passing secrets in CLI arguments.

For automatic updates add `command = ["my-inbox", "--json"]` to the same table. By default one successful command produces one JSON object every 60 seconds (set `interval_secs` to 1–86400; 10-second execution limit). Use `stream = true` **instead** of an interval for one object per line. After a stream exits, Rusti waits five seconds before restarting it. For repeated runs shorter than a minute the delay doubles up to five minutes. A run lasting at least a minute resets the delay to five seconds. Keep each object under 8192 bytes. Place and define each ID; at most 32 definitions are allowed. Monitors share a single producer. A reload retains values for unchanged definitions, and drops removed or changed producers. A push and command can target the same ID: the latest delivered value wins.

Only use trusted foreground programs. Argument arrays are executed as given, without shell expansion, not as a sandbox. Keep actions short (30-second limit, one at a time per ID). Avoid helpers that fork into the background; the daemon supervises direct children only.

## Umbriel colors

`rustictl theme export` asks the running daemon to write `umbriel-colors.toml` next to **its** `theme.toml`, using the active theme, not the caller’s directory. Use hex colors (`#RGB`, `#RGBA`, `#RRGGBB`, `#RRGGBBAA`) for exported tokens. Other GTK color expressions can still be used in GTK but cannot be exported. The export replaces the generated file atomically; it refuses symlinks. No export runs automatically. Include the file in a separate Umbriel configuration under `[include.optional]` with `files = ["umbriel-colors.toml"]`. The default development config is unchanged.

After `cargo build --release --locked --bins`, run `/usr/bin/python3 -I scripts/check-m4.py` (Pillow, `grim`, Umbriel, `dbus-daemon`, and a non-NVIDIA render node). It uses private XDG directories, one isolated bus for both D-Bus addresses, a stub audio client and a headless output. It tests widget pixels, width, reload, 60-second idle usage, child cleanup and exported colors, not physical input, power management or login.

## Launcher (Palette B)

In the isolated development compositor, hold Alt+Shift and press Space (apps), F (windows), V (clipboard) or W (wallpaper). The same shortcut closes the palette. Switch with Tab / Shift+Tab or type `a `, `w `, `c `, `wp `, `= ` / `calc `, `: ` / `em `, `p `, `n ` / `notes `, `f ` / `files ` or `> ` / `act `; start with `/` to search literally. Navigate with arrows, `Ctrl+N`/`Ctrl+P`, `PageUp`/`PageDown`, scroll or click, Enter to activate, Esc or outside click to dismiss. `rustictl status --json` exposes `launcher_mode` or null, never queries or results.

- Apps use the XDG desktop index (refresh with `rustictl reload`). Umbriel launches `gio launch` with the quoted desktop file path; the count tracks accepted requests, not successful app startup. Windows use live Umbriel IDs.
- Clipboard reads up to 500 previews on demand from an existing `cliphist` history. Rusti starts no watcher. If history is disabled, opening the launcher will not start collecting clipboard data. Enter passes the original record to `cliphist decode`, checks the row is still present, then sends the bytes to `wl-copy` via stdin. List and decoded output limits are 2 and 16 MiB. The palette drops its history on source change or close.
  - **Ctrl+F** pins or unpins the selected item. **Ctrl+S** toggles the pinned-only filter. Pins sort before other search matches. Selected entries tagged by cliphist as PNG, JPEG or WebP can show an in-memory preview (up to 8 MiB, 8 megapixels and 8192 pixels per side). Unsupported previews do not prevent copying.
  - Pins are bookmarks, not backups. They do not prevent deletion or eviction. Rusti stores up to 16 salted fingerprints in `$XDG_STATE_HOME/rusti/clipboard-pins.json` (default `~/.local/state/rusti/`, mode 0600). These are not encryption: guessed content can be checked against them. Remove this file to reset all pins. A matching preview and full payload can be recognized again after a new cliphist ID. Only the current 500 rows are eligible; verification stops after 32 candidates or two seconds. Unverified items appear unpinned.
  - Run `RUSTI_CHECK_CLIPBOARD=1 python3 -I scripts/check-control-center.py` with the release build, `cliphist` and `xkbcli` for the private keyboard and preview test.
- Under `[launcher]` in `config.toml`, set `wallpaper_dir` to an absolute directory and `wallpaper_command` to an argument array such as `["awww", "img"]`. Choose a trusted program; the absolute file path is appended as one argument without shell expansion. PNG, JPEG and WebP files are listed non-recursively. Preview uses `glycin-thumbnailer` and its loaders. No wallpaper program is installed or started automatically.
- In Wallpaper, select **Folder…** (`Ctrl+L`) to browse or type an absolute directory. Press Enter to open a folder, **Use this folder** (`Ctrl+Enter`) to save it, or Esc to cancel. **Reset** (`Ctrl+R`) restores the configured directory. The choice lives in `$XDG_STATE_HOME/rusti/wallpaper-folder` and does not change `wallpaper_command`. For a new selection, use a real directory rather than a symlink (UTF-8 path, at most 4096 bytes, no control characters). Existing absolute `wallpaper_dir` settings may point through symlinks. Linked image files are skipped.
- Press **★ Fav** (`Ctrl+F`) in Wallpaper mode (or run `rustictl wallpaper favorite PATH`) to mark or unmark local regular images in `$XDG_STATE_HOME/rusti/wallpaper-favorites.json` (`0600`, no symlinks), and toggle **Favorites** (`Ctrl+S`) to browse only favorited wallpapers. To opt into periodic changes, set `wallpaper_rotation_secs` (`10`–`86400`; `0` disables scheduling) and `wallpaper_rotation_collection` (`"all"` or `"favorites"`) under `[launcher]`, or advance on demand with `rustictl wallpaper next`. Rotation skips missing, unreadable, symlinked, or helper-rejected files, stays quiet on empty collections, resets its timer after manual selection, and stops scheduling when disabled (`wallpaper_rotation_active` in `rustictl status --json`).
- **Calc (`= ` / `calc `):** Evaluates bounded pure-Rust arithmetic expressions and unit conversions (length, mass, temperature, SI/IEC data sizes, time, volume, speed) in the background, cancelling superseded queries on every keystroke and discarding late results after source switch or dismissal. Activating copies the formatted result via `wl-copy`; arbitrary input is never executed as a command.
- **Emoji (`: ` / `em `):** Searches a built-in offline Unicode emoji catalog by name and keywords and copies the chosen emoji via `wl-copy`.
- **Projects (`p `):** Launches only explicitly configured `[[launcher.projects]]` entries from `config.toml` (`name`, optional symlink-free absolute `path`, and argument array `command`), shell-quoting every argument without user-query interpolation.
  - Optional `workspace = "rusti"` opens the project on the workspace of that name, which Umbriel creates if needed. This is a name, never a position: `"2"` is not the second workspace. If the workspace already has windows, Enter only switches to it. The same applies for ten seconds after a launch, while slow applications are still opening. Windows appear on the project workspace even if you switch away first. The exception is an application that hands over to a running instance elsewhere, as browsers do.
  - Optional `apps = [["code", "."], ["firefox", "https://example.org"]]` starts up to eight further argument arrays after `command`, all in `path`. It also works without `workspace`. If a program is not in the `PATH` of `rustid` or Umbriel rejects it, the others still start and the footer names the failed ones.
- **Actions (`> ` / `act `):** Runs a fixed set of explicit typed daemon actions (`Lock Screen`, `Suspend System`, `Log Out Session`, `Toggle Do Not Disturb`, `Toggle Caffeine`, `Toggle Lid-Awake`, `Toggle Control Center`, `Reload Rusti Config`). Destructive actions (`Reboot`, `PowerOff`) remain behind the Control Center's two-click confirmation guard.
- **Notes (`n ` / `notes `, opt-in):** Disabled by default until `note_dirs` (up to 16 normalized non-root absolute folders) is configured under `[launcher]` in `config.toml`. Searches local `.md`, `.markdown`, `.txt`, `.org`, `.rst`, and `.adoc` files (up to 512 KiB each, depth 6) on demand without background indexing, skipping symlinks, FIFOs, and inaccessible paths. Queries, note paths, and snippets remain strictly in memory for the open palette, are cleared on source switch or close, and are never logged, persisted to `launcher.json`, or exposed via `status`/`doctor`. Activating re-verifies folder containment and opens the note with `gio open`.
- **Agents (`ag ` / `agents `, opt-in):** Lists coding agents from [herdr-core](#coding-agents) with their state and its age, and keeps the selection while the list changes. Enter shows the agent in Herdr.
- **Files (`f ` / `files `):** Finds files and folders by name through the system's [plocate](https://plocate.sesse.net/) database. See [File search](#file-search).
- Only app counts and the last successfully applied wallpaper path go to `$XDG_STATE_HOME/rusti/launcher.json` (default `~/.local/state/rusti/launcher.json`).

### File search

Type at least two characters. Several words must all match, in any order and any case, and are taken literally. Exact names come first, then names starting with the first word, other names and finally matches elsewhere in the path below the search folder. Shorter names win, then recent changes. Enter opens the selection with its default application, `Ctrl+Enter` opens its folder and `Ctrl+C` copies its path unless query text is selected.

```toml
[launcher]
file_dirs = []       # up to 16 absolute folders; empty = home directory
file_hidden = false  # include paths with hidden components
```

Rusti has no index of its own. `plocate` runs only while you type and is stopped by the next key, after three seconds (`partial` in the footer) or when the launcher closes. The best 60 matches are shown. `node_modules`, `target`, `__pycache__`, version control folders and common tool caches are always left out. Queries and paths are never logged or stored.

New files appear after the next `updatedb` run, usually once a day (`plocate-updatedb.timer`). If the launcher says that your folders are not in the database, check `/etc/updatedb.conf`: on Btrfs, `PRUNE_BIND_MOUNTS = "yes"` can also skip a home directory on its own subvolume. Set it to `"no"` and run `sudo updatedb`.

`/usr/bin/python3 -I scripts/check-files.py` tests search and project workspaces with the release build, a private `updatedb` database, `foot`, `xkbcli`, `grim` and Pillow. Screenshots: `target/check-files/`.

Run `RUSTI_CHECK_M3B=1 bash scripts/check-m3a.sh` for the combined gate. In addition to M3a prerequisites it needs `gio`, `foot`, `xkbcli`, `glycin-thumbnailer` and PNG support. The test creates its own desktop entries, clipboard and wallpaper helpers, and two disposable windows. Input goes only to the verified headless compositor. Screenshots: `target/check-m3b/`.

## Control Center

Press `Super+Ctrl+O` in the standalone session. By default the third row pairs
**Caffeine** (`Super+Ctrl+I`) and **Lid Awake** (`Super+Ctrl+Shift+L`).
Caffeine blocks idle sleep. **On · App** means an app profile alone is
keeping it on. Lid Awake keeps the laptop awake when you close the lid.
Both tiles show the current system state. Click either to toggle it.

A compact media card appears while a player is playing or paused.
Rusti can show the cover and tint the card from its colors. It accepts local MPRIS
PNG/JPEG files (up to 2 MiB and 2048 × 2048) in `media-art/`, `vlc/art/`,
`rhythmbox/covers/` or `rusti/covers/` under the user cache directory. Other
sources, including web links, keep the music icon. No downloads or polling. Hover a workspace on the bar for its window
count and up to six distinct themed icons, without window captures or titles.
Aliases that resolve to the same icon appear once. After installing new desktop
entries, run `rustictl reload` to refresh the index.

- Use the arrow next to volume for microphone mute, outputs and the per-app mixer.
- Select **Power mode** for battery and power settings. The power icon at the top
  opens **Session and devices**, including **Displays**, **Notifications**
  and **System**.
- **System** mirrors CPU samples only while the bar metrics are active.
  Opening the System Monitor samples CPU load and temperature, used/total RAM, root
  filesystem usage, graphics and physical network traffic once a second only
  while visible. CPU and throughput need two samples. Intel shows a clock when
  load is unavailable. NVIDIA reports runtime power state without opening a GPU
  device. A dash means no reading, not zero.
- Click **Quiet mode** or **Caffeine** to toggle. Right-click (or focus and press Menu or
  Shift+F10) to enable for 15, 30, 60 or 120 minutes, or until turned off. The
  end time survives closing the panel. Restarting Rusti clears it. Timers
  measure awake time. Time asleep does not count towards the duration.
  After waking, the end time shown in the panel moves accordingly.
  Another toggle cancels the timer. While a Caffeine timer is running,
  automatic Desk and Travel transitions leave it alone. Rusti does not
  replay skipped transitions at expiry. An active app profile may still keep
  the screen awake independently. Fullscreen DND can still apply when manual DND expires.
- **Lock**, **Sleep**, **Log Out**, **Restart** and **Power Off** are under
  **Session and devices**. For the last three, click the same button again after half a
  second and within four seconds. Closing the panel cancels confirmation.

Use the back arrow to return to the overview. Press Escape to close the panel.

### Quick controls and project colors

Choose the pencil next to Focus. Use the arrows to reorder tiles, the minus
button to hide a tile and **Add a control** to bring it back. The default
layout still pairs Caffeine and Lid Awake. **Restore defaults** resets the
tile list, including any custom timers. Back discards the draft. **Apply**
saves both tabs and updates the panel without a restart. Press Tab to
reach a move arrow and Space to move the same tile repeatedly. If another
editor changes the file, the panel keeps the draft visible and refuses to
overwrite the file. Choose **Reload** to discard that draft and read the new version.

For a personal shortcut, enter a name under **New timer**, choose Focus,
Quiet or Caffeine and a duration of 1–1440 minutes, then select **Add**
and **Apply**. Each press starts or replaces that mode's timer. To stop
early, use the regular mode button. Removing a shortcut leaves an active
timer running. If you hid the mode button, add it back with the pencil.

The panel takes up to 12 tiles. An empty list hides just the tile area.
Built-in IDs are `wifi`, `bluetooth`, `quiet`, `power`, `caffeine`, `lid-awake`,
`microphone`, `sound`, `overview`, `projects`, `agents`, `files`, `tasks`, `spaces`
and `desk`. Bluetooth requires an adapter. Desk, Tasks and Spaces open
Rusti Desk. Projects, Agents and Files open the launcher. Each built-in
can appear once. Timer names must be distinct and fit on one line
(up to 24 characters). Names are plain text. Tiles cannot execute scripts.

```toml
[control_center]
tiles = [
    "wifi", "bluetooth", "quiet", "power", "caffeine", "lid-awake",
    "projects", { label = "Reading", timer = "focus", minutes = 25 },
]

[launcher.project_colors]
Studio = "mint"
"Client work" = "sky"
```

**Project colors** uses the exact workspace name of a project from
`[[launcher.projects]]` or Rusti Desk. Blank, numeric and ambiguous names
receive no stripe. Rusti considers all monitors. If two live workspaces
share a project name, opening that project or restoring one of its apps
by name is blocked until the conflict is resolved. **Auto** assigns a stable color derived from the name.
Choose lavender, sky, mint, amber, rose or coral to override it, or **Off**
to hide it. Workspace alerts take priority. Desk edits refresh the bars
and the open project list together. If the selected project disappears or
changes, the launcher closes to prevent opening a different target.
Customize lists duplicate workspace assignments when you open it. If file
monitoring is unavailable, run `rustictl reload`.
A saved color follows the workspace name if it is reused.

### Rusti Settings

Open the gear in the Control Center. Adjust bar width and opacity, dock icon
size, animations, battery warnings and automatic Desk/Travel profiles.

Under **Color profile**, choose **Mist** (blue), **Ink** (violet), **Sage**
(green) or **Ember** (amber), then **Apply**. Fixed profiles turn off automatic
wallpaper accents and preserve the fonts and radius from `theme.toml`.
**Custom** restores the colors from that file without overwriting it.
**Wallpaper** keeps the saved base and samples the next image you choose.
On startup, Rusti also samples the last wallpaper selected through Rusti
without changing the picture or running the wallpaper command again.
Missing or unreadable images leave the fixed profile in place.
In `config.toml`, `[appearance] profile` accepts `custom` (default), `mist`,
`ink`, `sage` or `ember`. Set `wallpaper_accents = false` under `[launcher]`
for fixed colors. Existing `export_umbriel_colors` preferences still apply.

Scroll down to show or hide custom bar widgets. Setting a widget ID to
`false` in `[widget_visibility]` stops its producer without changing placement.
Enabling it again can restart its configured command.

**Apply** saves and reloads without restarting Rusti. Back or Escape discards
unapplied changes. The editor uses the existing `config.toml` (up to 1 MiB),
not a separate store. The file and its directory must be user-owned, writable
and not writable by others. Symlinks and multiply linked files are refused.
Rusti validates the result and rechecks the original contents immediately
before replacing the file (mode `0600`). If the file changed, review the
draft before choosing **Reload** to read the new values. If the stylesheet
is invalid, Rusti keeps the previous live settings and colors together.
Repair the stylesheet and reload to apply the saved file. Explicit reloads
also scan application entries in the background.

## Wi-Fi and Bluetooth

On the overview, click a tile to turn its radio on or off. Use the arrow beside an enabled tile to manage connections without toggling power.

- **Bluetooth:** Connect or disconnect paired devices. Battery level is shown if BlueZ provides it. Choose **Search** to include nearby devices, then confirm **Pair** for the intended device. Some pairing methods require an external agent. Use the trash icon and confirm **Forget** to remove a pairing.
- **Wi-Fi:** Select a network or choose **Rescan**. Confirm before connecting or disconnecting. For a new supported secured network, enter the password in the masked field. NetworkManager manages connection profiles. The password is not passed to a shell, CLI or control socket. Switching networks can interrupt remote sessions.
- The back arrow returns to the controls. Escape or an outside click dismisses the panel. Closing a panel cannot undo a request already delivered to BlueZ or NetworkManager.

## Displays & Docking

Select an advertised resolution and refresh rate for a single active display,
or for a laptop panel (`eDP`) and one external monitor. With both active, choose
**Above**, **Below**, **Left** or **Right** relative to the laptop.

Save selection stores the advertised modes and position for matching screens. The saved choices are preselected on the next visit. **Test** applies the selection through Umbriel. Choose **Keep** to use it for
this session only, or **Revert** to go back. Leaving the page or not confirming
within 15 seconds also requests a rollback. Rusti checks the actual modes and
positions; it does not edit your saved Umbriel profile. If the compositor stops
responding or hardware is disconnected, restoration cannot be guaranteed.

## Optional laptop controls

Open **Battery & Power** for available power profiles and battery details. Battery controls only appear on supported hardware. Docking status is on **Displays & Docking**.

- **Remaining time & power draw:** Reads UPower `TimeToEmpty`, `TimeToFull`, and `EnergyRate`. Rusti treats missing or zero estimates, durations over seven days, and readings below 50 mW or non-finite power values as unavailable.
- **Docking profile:** Observes active physical Wayland outputs (`eDP*`/`LVDS*`/`DSI*` vs external displays, ignoring virtual headless/nested/writeback outputs) to report `Mobile`, `Docked`, `Clamshell`, `External`, or `Profile unavailable` without changing display layouts automatically.
- **Charge limits:** Discovers system-scope Linux sysfs `/sys/class/power_supply/*` batteries (`type = Battery`, skipping peripheral `scope = Device` batteries and empty `present = 0` bays) exposing `charge_control_end_threshold` (falling back to `charge_stop_threshold`) read-only on startup, when opening Control Center, and on resume from sleep. Presets (`80%`, `100%`, filtered strictly above any reported start threshold) are shown **only** when the kernel attribute is writable by the current user and at least one preset differs from the active limit; thresholds are never changed without an explicit click. Read-only attributes are displayed with `(read-only)` and no write controls.

### Automatic laptop profiles (optional)

Add to `config.toml` to enable. Omit either brightness setting to leave it alone.

```toml
[laptop]
automatic = true
# desk_brightness = 75     # 1–100
# travel_brightness = 40
```

The **Battery & Power** page shows the automatic laptop mode when enabled. Detection starts
two seconds after launch to allow for login defaults. After three seconds
of stable conditions, Rusti requests available settings once:

- **Desk** (AC and a connected external display): Balanced, Caffeine and Lid Awake on.
- **Travel** (battery, open lid, enabled and powered internal panel only): Power Saver, both off.
- **Manual** (AC without a dock or battery with a monitor): keep existing settings.

Unknown power or display state cancels the timer. Virtual outputs do not count.
Travel can start on battery at launch or when AC is disconnected. On dock
removal, the display disconnect may follow power loss by up to three seconds.
If already using an external display on battery, losing the display alone
stays Manual until AC returns: a sleeping monitor can vanish just like an
unplugged cable. This also applies if you physically disconnect just the monitor.

Manual input during a pending transition takes priority for that target only,
including during missing readings. Entering Manual or returning to the applied
rule cancels the pending transition and its exceptions. Manual never re-applies
an already settled profile. No automatic charge
limit, resolution or refresh rate changes. Turning `automatic` off stops future
actions without undoing previous ones. Re-enabling it starts fresh detection
and applies the matching rule again after the delay.

### Low battery

In **Settings → Laptop**, choose a threshold (1–50%) and turn warnings or
Power Saver on or off independently. Defaults:

```toml
[battery]
warnings = true
threshold = 20
power_saver = false
```

Rusti warns once at or below the threshold while discharging, including at
startup. It uses the displayed percentage. Unknown readings neither trigger
nor reset the warning. Connecting AC or going above the threshold rearms it.
The **Rusti Battery** notification follows normal history, mute and DND rules.

Power Saver is a separate, one-time request if the profile is available.
Enabling either option while already low can trigger it immediately. Choosing a
profile in Rusti on battery blocks this extra request until AC returns. Rusti
doesn't keep enforcing Power Saver or restore an old profile on AC. The existing
Desk and Travel rules still apply on mode changes. These options also work in
Manual mode and with laptop automation off. Neither changes charging limits.

## Notifications

For development, run `rustid` only in the isolated harness, **not on the live session bus**. It requests `org.freedesktop.Notifications` without replacing or queueing behind another owner. A conflict or bus loss disables notifications and DND, not the rest of the shell. No other notification daemon is required.

- Up to three non-focusing cards appear at the top center of the focused monitor. Click the body for the client's `default` action, if advertised, or select a labeled action. `invoke-latest` never guesses a fallback. Actions signal the sender; they do not execute commands. Resident notifications stay open after invocation.
- Open **Notifications** in Control Center or click the tray group's badge to read history. Use Unread to filter and Mark all read to acknowledge the history. Opening the page leaves unread counts intact. The badge shows unread items up to `9+`, or a dash in Do Not Disturb. DND hides current cards and suppresses new ones without replaying them later.
- History and DND live in RAM until the service stops. The store holds at most 50 entries (including active transients), favoring unread critical alerts while retaining the latest ten entries. Transients never enter history or unread counts. Replacing a live ID updates one entry and resets its deadline. By default low/normal urgency expires after 3/5 seconds and critical never expires. Explicit zero means no expiry. Expired history loses its actions; dismiss, client close and clear remove entries.
- Freedesktop 1.3 capabilities: `body` and `actions`. Plain text only: 128/256/4096 UTF-8 bytes for app/summary/body, up to eight actions with 128-byte keys and labels. No image data, file paths, markup, sounds or URL loading. `rustictl status --json` exposes availability, DND and counts, not notification text or action keys.

- History groups entries by the sender's app name, most recent group first. Actions and unread counts still belong to individual entries.
- In **Rusti Settings → Notifications**, mute pop-ups for apps in history or unmute a saved rule. Apply saves only the app names you edit, not message content. Rules use the exact, case-sensitive name supplied by the app (up to 128 UTF-8 bytes), not a verified identity. Apps sharing a name share a rule. Muted messages still count as unread and retain normal actions and expiry. Suppressed transients are discarded.
- **DND in fullscreen** is off by default. When enabled, a visible fullscreen window with global focus activates **Auto**. A maximized window or remembered focus on a different workspace does not. Toggle DND to override Auto until fullscreen ends. Your latest manual choice remains in effect afterwards. Suppressed cards never reappear on exit or unmute.

Equivalent `config.toml` example:

```toml
[notifications]
fullscreen_dnd = true

[muted_apps]
"Example Mail" = true # false restores pop-ups
```

The isolated `scripts/check-control-center.py` gate uses a private bus and a
headless compositor. Its notification scenario also needs `busctl`,
`notify-send` and the Python GTK 4 bindings.

### Optional agent attention alerts

`scripts/rusti-agent-attention` is an event hook, not a watcher. It requires the standalone Rusti session, `notify-send` and GNU `timeout`. It sends a normal **Rusti Agents** notification with a fixed agent name, never the hook input, project path or command. DND and app mute rules apply. It produces no approval decision. If the desktop bus is unavailable the request still needs your attention in the terminal.

To opt in, install the executable in a trusted directory and point your agent at it. For example, merge this entry into [Claude Code's notification hooks](https://code.claude.com/docs/en/hooks#notification), replacing the example path with the absolute installed path:

```json
{
  "hooks": {
    "Notification": [{
      "matcher": "permission_prompt|elicitation_dialog|elicitation_url_dialog",
      "hooks": [{"type": "command", "command": "/absolute/path/rusti-agent-attention claude"}]
    }]
  }
}
```

For [Codex](https://developers.openai.com/codex/hooks/), attach `/absolute/path/rusti-agent-attention codex` to `PermissionRequest` as a command hook. Use one hook per event. Rusti does not install or enable agent hooks automatically; remove the entry to opt out.

## Coding agents

Rusti can list the coding agents that run inside `herdr-core`. It never starts, stops or writes to an agent. This is off by default. Add the following table to `config.toml` to enable it. Ember Slim shows alerts in Spaces automatically. For a separate counter in the left bar, also add `"agents"` to a `[bar]` section or group.

```toml
[agents]
command = ["/home/user/.local/bin/herdr-core", "events", "--json"] # empty = off
socket = "/run/user/1000/herdr-core/default.sock"                # optional
focus = ["/home/user/.local/bin/herdr-app", "do", "agent.focus", "--terminal"]
window = "herdr-app"
notify = false
```

- `command` runs for as long as it is configured, with or without the bar module, because the launcher and notifications use it too. Rusti restarts it after 1 to 60 seconds if it ends.
- `herdr-core events` starts herdr-core when it is not running. Set `socket` so that Rusti waits for that path instead, and a core you stopped stays stopped.
- `focus` gets the terminal address, such as `t7`, as its last argument. It has five seconds. Rusti then focuses the Umbriel window whose app ID is `window`.
- The bar counter shows the most urgent group: waiting for you (warning color), stopped with an error (error color), finished but not yet seen (accent color), working, or idle (muted). The tooltip counts every group. The module is hidden without agents. Click it for the launcher list, or run `rustictl toggle launcher --mode agents`.
- An agent is a terminal whose program reports a status. Helpers started by another agent are folded into it as `2 helpers working`. A helper that waits for you gets a row of its own.
- With `notify = true`, an agent that waits for you or finishes unseen for a second sends one normal **Rusti Agents** notification with the program name, its state and a **Show** action. It shares that name, and therefore its mute rule, with the [attention hook](#optional-agent-attention-alerts); use one of the two. Agents already waiting when the list first loads are not announced; changes while the source reconnects are.
- Rusti drops terminal titles, messages and command lines while parsing. `rustictl status --json` has counts only.

`scripts/check-agents.py` tests all of this on a private headless desktop with a scripted stand-in for herdr-core.

## Screenshots and recordings

`rustictl capture region` (select with `slurp`) and `rustictl capture screen` (all displays) copy a PNG to the clipboard with `grim` and `wl-copy`. A cancelled or failed capture leaves the clipboard alone. A small card then appears at the bottom right of the focused display. It never takes the keyboard and is hidden before the next picture is taken. Hovering pauses its timeout.

- **Save** writes `Screenshot_<date>_<time>.png` without overwriting anything, then offers **Show in folder**.
- **Edit** and **Copy text** appear only when the configured program is installed. **Edit** saves the screenshot first and appends the saved file's path to `editor`, so in-place edits are kept. **Copy text** runs `<ocr…> <image> stdout`, the argument order of `tesseract`, and copies the UTF-8 text it prints (up to 1 MiB, 60 seconds). A wrapper script can ignore the second argument.
- Until you save it, the image exists only in `$XDG_RUNTIME_DIR` (mode 0600) and is deleted with the card. If `rustid` was killed, the next start removes what it left. As with any copied image, a clipboard manager such as `cliphist` may keep its own copy.

If a recording ends while a screenshot card is open or a selection is in progress, its card appears afterwards.

`record-region` and `record-screen` (the focused display) need the optional `gpu-screen-recorder` and write `Recording_<date>_<time>.mp4`. While recording, the bar shows a red dot with the elapsed minutes. Click it, press either recording key again or run `record-stop` to finish. Rusti sends SIGINT and allows ten seconds to finalize the file before killing the recorder. Quitting `rustid` does the same. The recorder also stops and saves if `rustid` crashes or the compositor disappears. If a recording fails, run `gpu-screen-recorder` in a terminal to see why: its output can contain file names, so Rusti does not log it.

```toml
[capture]
screenshot_dir = ""     # absolute folder; empty = XDG pictures folder/Screenshots
recording_dir = ""      # absolute folder; empty = XDG videos folder/Recordings
card_timeout_ms = 6000  # 1000–120000; 0 = copy only, no card for anything, including errors
editor = []             # e.g. ["satty", "--filename"]
ocr = []                # e.g. ["tesseract", "-l", "eng"]
audio = false           # also record the default audio output
```

The session template binds **Print** and **Shift+Print** to screenshots, and **Mod+Print** and **Mod+Shift+Print** to recordings. If `rustid` does not answer or predates this feature, the screenshot keys still copy to the clipboard. Run `python3 -I scripts/check-capture.py` after a release build to test all of this on a private headless desktop with a stand-in recorder. It does not make a real GPU recording.

## Workspace

| Crate | Role |
| --- | --- |
| `rusti-core` | TOML config (`[bar]`, `[[bar.groups]]`, `[services]`), dark theme tokens (`@rusti_*`), and control socket protocol |
| `rusti-umbriel` | Async Umbriel 1.0 JSON-lines IPC client and compositor snapshot state |
| `rusti-services` | Async D-Bus & system backends (audio, UPower, NetworkManager, BlueZ, MPRIS2, SNI/DBusMenu tray, notifications, backlight, `/proc` metrics, `systemd-logind`) |
| `rusti-ui` | GTK4 layer-shell left bar, notification toasts and history, lazy Control Center / Calendar / OSD overlays, live CSS/config watcher, and `rustid` daemon |
| `rusti-cli` | `rustictl` synchronous control binary |

## Runtime and test dependencies

See [Contributing](../CONTRIBUTING.md) for headless tests and lint commands. Depending on the harness, local tests also need `umbriel`, `dbus-run-session`, `jq`, `grim`, Python with PyGObject, GTK4 introspection, Pillow and `foot`. Tested together: Rust 1.100.1, GTK 4.24.2, `gtk4-layer-shell` 1.3.0 and Umbriel 1.1.0.

The bar's status module uses one optional `pw-dump -m -N` subscription for capture indicators. Amber means microphone, green camera and violet screen capture (including local recording). A recognized running source must have an active outgoing link. Muting does not end a capture session. A filter keeping a physical input active can also light the indicator. Rusti does not open devices, save stream metadata or expose application names. This is a convenience indicator, not a security guarantee: direct ALSA/V4L2 access, unrecognized sources and activity while the monitor is unavailable can be missed. To exercise the indicators with private null adapters, run `RUSTI_CHECK_PRIVACY=1 python3 -I scripts/check-control-center.py` after a release build (requires `pipewire`, `pw-cli`, `pw-link` and `pw-dump`).

At runtime the audio controls need `pactl` and a PulseAudio-compatible server such as `pipewire-pulse`. The default Lock command is `swaylock -f`; install `swaylock` or change `services.lock_command` before relying on it. Locking a nested display does **not** secure the host session. See the [login template](../session/README.md) for lock-before-suspend checks.

## Isolated Dev Harness and Acceptance Gates

Validate the isolated Umbriel config offline:

```sh
umbriel config validate -c config/dev-umbriel.toml
```

Launch an interactive Umbriel window running `rustid` against `config/`. The nested session has its own Wayland display, session D-Bus, XDG runtime/config/cache/state directories and Umbriel socket.

> **The nested window is not a hardware sandbox.** Audio, Wi-Fi, Bluetooth, brightness, Caffeine, Lid-Awake, Suspend, Reboot and Power Off can affect the real machine. Reboot and Power Off require another click on the same button between 500 ms and 4 s after the first. Faster clicks are ignored. Suspend takes one click and releases rusti's own Lid-Awake inhibitor first.

Interactive `rustid` uses `PULSE_SERVER` if set, otherwise the host's `$XDG_RUNTIME_DIR/pulse/native` socket if present. `--headless` does not forward the audio connection. The automated M2 check uses a local `pactl` stub. Keep screenshots private: they can include the host's Wi-Fi or Bluetooth names.

Nested shortcuts use `Alt+Shift` plus `B` (bar), `O` (Control Center), `D` (Do Not Disturb), `A` (invoke latest), `X` (dismiss latest), `I` (Caffeine), `L` (Lid-Awake), `Up`/`Down`/`M` (volume/mute), `R` (reload), `Return` (terminal), `Q` (close window) or `Escape` (quit the nested session).

```sh
./scripts/dev-nested.sh
```

`rustictl toggle caffeine` requests a logind `idle` inhibitor. `lid-awake` requests `handle-lid-switch:sleep`. An accepted command does not guarantee that logind granted the request: check `caffeine_active` and `lid_awake_active` in `rustictl status --json`. A separate idle locker may not honor logind's idle inhibitor.

Run the automated off-screen M1 acceptance gate (bar geometry, dock focus width stability, bar toggle, live file-watcher reload, malformed TOML/CSS resilience, PNG screenshot, 60 s idle RSS/PSS/CPU/NVIDIA check, clean shutdown, host log isolation):

```sh
./scripts/check-m1.sh
```

Run the automated off-screen M2 acceptance gate (isolated headless Umbriel + private session D-Bus + `scripts/mock-tray-mpris.py` SNI/DBusMenu/MPRIS2 client + self-contained stub `pactl` leaving live PipeWire audio untouched; verifies exact 36 px bar width collapsed & expanded with mock tray, Control Center `rusti-popup` at exact `x = 44 px` & mapped `rusti-popup-backdrop`, `m2-control-center.png` screenshot — defaulting to `target/check-m2/`, real 35%→40% volume `rusti-osd` map & auto-hide, `SIGKILL` tray crash eviction, host system-bus `logind` `caffeine` & `lid-awake` toggle/release, 60 s post-popup idle RSS/PSS/CPU/NVIDIA check with live `pactl subscribe`, zero `Gtk-WARNING`s, clean `rustictl quit` proving `pactl subscribe` and all isolated processes are reaped, and host log isolation):

```sh
./scripts/check-m2.sh
```

Optional overrides for `scripts/check-m1.sh` and `scripts/check-m2.sh`: `IDLE_SECS=60`, `RUSTI_RENDERER=cairo|ngl`, `RUSTI_ALLOW_NVIDIA_DIAG=1` (diagnostic only — exits with code 2 when bypassing NVIDIA maps and never reports a gate pass), `SKIP_BUILD=1`, `RUSTI_M2_SCREENSHOT_DIR=...` (M2 only), `SCREENSHOT_PATH=...`.

For M3a, install `notify-send` (libnotify with action support), `busctl` (systemd) and `timeout` (coreutils). Run from the repository root:

```sh
./scripts/check-m3a.sh
```

This runs the M2 gate in Cairo mode with an additional private-bus scenario. It checks the headless compositor, sockets and notification owner PID before sending synthetic messages. It verifies replacement, expiry, an exact action reply, DND, transient exclusion, dismissal, clearing, counts, layer geometry and release of the name before bus teardown. The same temporary logind inhibitors as M2 are exercised. Screenshots under `target/check-m3a/` can contain host device names; keep them private. Test physical clicks, keyboard shortcuts, focus and monitor changes separately in the nested session.
