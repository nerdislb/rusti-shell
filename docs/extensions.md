# Widget extensions

Open **Control Center → Customize (pencil) → Widgets**. Choose **Bar**,
**Desktop** or both, then select **Apply**. Back discards the draft. The
desktop starts empty. Turn off the last desktop selection to remove the
layer. The original bar layout and its existing widgets stay independent.

| Widget | Bar | Desktop |
| --- | --- | --- |
| Clock & date | Day of month | Local time and date |
| Desk tasks | Number open | Number open, without titles, projects or notes |
| Note | Short label | Up to two lines |
| Push | Percentage or short label | Text and optional progress meter |
| Active bar widget | Already on the bar | Mirror of its text and percentage |

Mirrors use the original producer. Removing or disabling the bar widget
also hides the mirror. Icons, tooltips, dashboards and actions stay on the
original widget. Icon-only widgets have no desktop display. The task
counter uses one reader for both areas. It stops watching the Desk list
when neither placement is visible and reads a fresh count when shown again.
A missing list means zero tasks. A malformed or unsafe list hides the count.
External publishers can still send updates while the cards are hidden.

## Add a widget

Use `extensions.toml` next to `config.toml`, usually in `~/.config/rusti`.
The same `RUSTI_CONFIG_DIR` and XDG rules apply. Copy the entries you want
from [the example](../config/extensions.example.toml) into this file.
For example, define a live progress display with

```toml
[build]
version = 1
title = "Build progress"
source = "push"
```

Open Widgets again, select Desktop for **Build progress**, then Apply. Send a
sample reading from a terminal in the same session.

```sh
rustictl widget set build '{"text":"Rusti","percent":74}'
```

Each reading replaces the previous one. Send `{"visible":false}` to clear
it. A push widget is blank until it has text or a percentage. Values are
held in memory and cleared when disabled on both surfaces, removed,
redefined or restarted. No build is started or tracked automatically.
Avoid secrets in command arguments. Only the plain text and integer
percentage (0–100) from the [widget payload](reference.md#custom-bar-widgets)
are displayed. The catalog cannot run code, load scripts, register click
actions or name a network endpoint.

For a fixed label use `source = "note"` and supply a `text` field. Use one
section per widget. IDs use 1–64 ASCII letters, digits, hyphens or
underscores. Reserve `clock`, `tasks` and all IDs used in `[widgets]`.
Titles allow up to 36 characters and notes up to 96. Use single-line text.
Unknown fields and unsupported versions disable that entry. A malformed
TOML file, more than 16 entries or a file over 32 KiB disables the custom
catalog. Built-in widgets and original producers remain available. Use a
regular file owned by you, without links or write access for other users.
The editor warns about rejected entries. Fix the file and reopen the editor.
Rusti watches the file alongside the theme. Use `rustictl reload` if needed.

## Placement and privacy

The editor writes only the selected keys in `config.toml`. An equivalent
manual selection is

```toml
[bar_extensions]
tasks = true

[desktop_widgets]
clock = true
tasks = true
build = true
# "widget:inbox" = true  # Mirror a configured, visible bar widget
```

Keep at most three selections per area. On manual overflow, Rusti takes
the first three eligible entries in order of clock, tasks, custom IDs and
then mirror IDs. Missing IDs stay dormant. Reinstalling an ID with a saved
selection reuses that placement. Turn off both selections before removing
an entry to forget its placement.

Cards stay at the top right behind applications, on the first output used
for this session. They reserve no workspace, take no focus and let clicks
pass through. Disconnecting this output hides the stack until the same
connector returns. The new badges and desktop cards hide during Focus,
private app profiles, session lock or inactivity, known screen sharing
and Rusti capture. They also hide when session or PipeWire status is
unknown. Existing bar widgets keep their original behavior. A recorder
outside Rusti and PipeWire can escape detection. Enable Focus before
showing a sensitive screen to others.
