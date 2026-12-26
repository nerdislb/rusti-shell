# Changelog

See the [roadmap](ROADMAP.md) for planned work. Entries below describe changes already merged.

## Unreleased

- Make month and year arrows visible in dark calendars. Use English throughout the launcher and keep German search aliases for system actions.
- Keep private banners and calendar titles hidden if screen sharing was detected and its status source fails. Wait for the focused output before showing a banner.
- Fix Spaces with linked agents. Protect changed project definitions and keep unrelated workspaces usable when names collide.
- Reuse the original snooze time after a failed write. Check ambiguous running apps on resume and allow immediate retries after a rejected launch.
- Preserve settings drafts and display selections during lock contention. Retry a failed Umbriel color export on reload.
- Explain unavailable window previews in Control Center and clear session confirmations on Back. Serialize release staging and test interrupted recovery in CI.

- Add local history for 16 settings in Desk → Recovery. Compare saved values, restore one setting and keep an undo copy.
- Protect up to 30 manual settings backups from rotation and allow deliberate deletion of one entry or the full history. Require a synced undo copy before restoring a setting.
- Save sessions on request and review each workspace before reopening a verified project or missing installed apps. Check for moved folders and unavailable apps again at confirmation and ignore repeated clicks.

- Queue notification actions in input order so turning Quiet off wins over a preceding timer. Refresh the Focus end time after waking.
- Keep keyboard focus on a moved Control Center tile.
- Hide project stripes on all outputs and in the launcher while two named workspaces have the same name. Refuse ambiguous project launches and restores.

- Customize up to twelve Control Center tiles with the pencil button. Reorder shortcuts, restore defaults and save named Focus, Quiet and Caffeine timers.
- Match named project workspaces to launcher results and previews with automatic or hand-picked colors.
- Show an unavailable microphone when its mute state cannot be read.
- Release popup input and the backdrop in the same frame so a fading launcher cannot steal the next click.
- Open Umbriel's workspace overview from the bar, launcher or `rustictl toggle overview` and drag windows between workspaces. Rusti's controls respect the live preview settings.
- Clip native background blur to the rounded Ink bar, keeping the six-pixel gaps clear.

## 0.3.0-beta.1 · Local build · 2026-12-23

- [Rusti Desk](docs/desk.md) opens from the Control Center. Today, Agents, Projects, Clipboard, Shortcuts and Settings run on demand.
- Notification history supports explicit read status, unread filtering, dismissal by group and priority for critical alerts. Screen capture suppresses notification banners on recognized streams.
- Due reminders go into a private, bounded inbox with snooze and completion.
- The launcher requires confirmation for logout, filters agents and clipboard with Ctrl+G, and reopens individual workspace applications with Ctrl+number.
- Displays recalls matching profiles for a manual trial. The local installer supports switching previously staged builds.


## 0.2.0-beta.1 · 2026-12-23

First public source release under the MIT license. The notes below cover changes made during development leading up to this beta.

### Added

- Optional `agents` bar module and launcher source for coding agents running in herdr-core: a count colored by the most urgent state, a live list sorted by who needs you, and Enter to show the selected agent. Off until `[agents]` is configured.
- `agents.notify` sends one **Rusti Agents** notification with a **Show** action when an agent waits for you or finishes unseen. Do Not Disturb and per-app mute apply.
- `rustictl capture region|screen` copies a screenshot and shows a small card to save it, open it in an editor or copy its text. Unsaved images stay in the private runtime folder and disappear with the card.
- `rustictl capture record-region|record-screen|record-stop` records with the optional `gpu-screen-recorder`. A red indicator in the bar shows the elapsed minutes and stops the recording on click.
- The launcher finds files by name (`f ` or `rustictl toggle launcher --mode files`) through the existing plocate database. Enter opens a file, `Ctrl+Enter` its folder and `Ctrl+C` copies the path. `launcher.file_dirs` and `launcher.file_hidden` set what is searched.
- Project shortcuts can open on a named `workspace` and start up to eight more `apps`. If the workspace already has windows, Enter only switches to it.
- Optional read-only iCloud agenda with multiple calendars, color markers, temporary visibility filters, in-place refresh, optional half-hour sync and next-event clock tooltip.
- The calendar supports local one-shot reminders, marked dates and catch-up on startup and resume.
- Settings offers Mist, Ink, Sage and Ember color profiles. Workspace hover previews collapse duplicate icons and refresh on window changes and config reload.
- Mist & Ink volume and brightness overlays, an optional swaylock color preset and opt-in input alerts for Claude Code and Codex.
- The status module shows microphone, camera and screen capture indicators only while recognized PipeWire sources are in use.
- Control Center exposes guarded Log Out and Restart actions directly, plus duration choices for Caffeine and Do Not Disturb.
- The media card shows local cached album art with a subtle matching tint and falls back to the music icon without downloading images.
- The Mist & Ink Control Center groups live summaries and media controls in a compact overview. Workspace tooltips show available local app icons without screen captures.
- The AI usage dashboard shows local logos beside Claude, OpenAI and Antigravity.
- The update helper can include AUR packages with `--aur` and `yay`.
- The system updates widget includes a compact package table, a manual Refresh button even at zero or after errors, and an optional interactive Update button. It checks again when the terminal exits.
- Rusti Settings offers low-battery warnings and a separate opt-in Power Saver request at a configurable threshold.
- The clipboard launcher previews selected images and supports pinning and filtering existing cliphist entries without saving a second history.
- Notification history groups messages by app. Rusti Settings can mute pop-ups per app and automatically enable Do Not Disturb for focused fullscreen windows.
- Rusti Settings in the Control Center edits bar and dock appearance, wallpaper accents, animations, laptop automation and custom widget visibility. Apply saves to `config.toml` and reloads the shell in place.
- Right-clicking a dock application now opens a context menu to pin, unpin, move up/down or reset pinned applications, and pinned dock icons can be reordered by dragging vertically without launching an app. Interactive pin changes persist in `$XDG_STATE_HOME/rusti/dock-pins.json` until `[dock].pinned` in `config.toml` changes.
- Dock icons with multiple live windows now display a compact count badge without widening the 36 px bar and open a live-updating window picker popover on click while preserving direct focus for single-window apps (text metadata only, as Umbriel IPC does not expose safe window preview streams).
- Clicking the optional AI usage meter in the bar now expands an anchored AI usage dashboard showing per-provider usage, time windows, local reset times, and optional configurable quota warnings (`--warn`, `--critical`, `--no-warnings`) while distinguishing stale, unavailable, and zero usage without exposing account identifiers or credentials in status or logs.
- Connected Bluetooth headsets that expose `org.bluez.Battery1` now show their live charge percentage in the vertical bar, status tooltip, and Control Center, updating on reconnects and hiding the charge label when battery reporting is unavailable.
- Control Center audio controls now include live per-application playback volume sliders and mute toggles (`pactl list sink-inputs` / `sink-input` events), clearer active output indication, and graceful handling of disappearing streams and unplugged outputs without automatic rerouting.
- Control Center now exposes supported system power profiles (`org.freedesktop.UPower.PowerProfiles` with `net.hadess.PowerProfiles` fallback) and enforces MPRIS2 player capabilities on media actions, reflecting external changes, disabling unsupported actions, and recovering cleanly when a player or power service disappears.
- Optional wallpaper-derived theme accents (`launcher.wallpaper_accents`, `launcher.export_umbriel_colors`, `rustictl theme from-wallpaper`, and `rustictl theme restore`) with WCAG 2.1 contrast enforcement for light and dark wallpapers, coordinated `umbriel-colors.toml` export, motion-respecting transitions, fixed-theme restore, and last-valid-color retention on errors.
- Wallpaper favorites (`Ctrl+F` / **★ Fav** in the launcher or `rustictl wallpaper favorite <PATH>`) with a **Favorites** collection filter (`Ctrl+S`) and optional periodic wallpaper rotation (`launcher.wallpaper_rotation_secs`, `launcher.wallpaper_rotation_collection`, and `rustictl wallpaper next`). Rotation skips missing, unreadable, or symlinked files, handles empty collections quietly, preserves manual selection, and stops scheduling when disabled.

### Changed

- The launcher slides in and out by 10 pixels instead of zooming. Scaled text left about 15 MiB of cached glyphs after the first opening.
- `rustid --version` prints the version. Any other argument is refused instead of starting a shell.
- Workspace buttons now stay in place when the set of targets is unchanged, so focus changes can animate smoothly. Urgent states appear immediately and reduced motion is respected.
- Hover, running applications and focused windows are easier to distinguish without changing the 36-pixel bar or its reserved area.
- On GTK 4.24+, Control Center, calendar, launcher, OSD and notification cards now request native Wayland background blur on the panel surface only (excluding the transparent dismissal backdrop), and launcher panel translucency now matches other popups while preserving readable contrast without blur.

### Fixed

- Rebuilding the bar after a reload or a monitor change frees the old dock. Its drag gesture kept it alive.
- Freed image buffers return to the system. After decoding a wallpaper, the daemon could keep tens of MiB of unused memory for the rest of the session.
- Audio volume and mute commands now coordinate with the `pactl subscribe` watcher so rapid media-key bursts and direction changes cannot revert the OSD to a stale level.
- The volume and brightness OSD now keeps an empty click-through input region across layout changes and stops all progress frame callbacks on dismissal, hiding, unmap, shutdown, and reduced-motion reloads.
- Dismissed popups, launcher surfaces and fading-out notification toasts now keep their pointer input region empty across layout passes and drop focusability immediately while playing their exit animation.
