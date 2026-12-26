# Rusti Desk · 0.3.0-beta.1

Open the grid next to Settings in Control Center, launch **Rusti Desk** from the app list, or run `rusti-desk`. The sidebar remains 36 logical pixels wide by default. Desk runs only while its window is open. It uses Python 3.11+, PyGObject and GTK 4.16+. The shell itself has no additional dependencies.

## Everyday use

- **Notifications.** Opening the history leaves unread counts intact. Use Unread, Mark all read or Dismiss group. Group actions only affect the displayed revisions. An unread critical alert moves up and has priority over ordinary old messages in the 50-entry memory buffer. The most recent ten entries remain eligible even if older entries are all critical. Stopping Rusti clears this buffer.
- **Presentation.** Rusti suppresses pop-ups during its recordings and while a recognized screen stream is running. If the stream monitor fails during detected sharing, Rusti keeps banners and calendar titles hidden until it can confirm sharing ended. It never replays suppressed banners. Starting without a working monitor cannot detect a new share. Use Quiet mode before sharing when the capture method is unknown. A deliberately opened calendar, history or clipboard remains visible.
- **Today.** View the local calendar snapshot and tasks, complete a delivered reminder or snooze it for ten minutes, rounded up to the next minute. Refresh to see changes. Delivery keeps the last 64 outstanding reminders locally, including quiet hours. Completing a reminder clears it from Desk. Notification history stays independent.
- **Agents.** The page refreshes every four seconds while visible. With the standard Herdr integration, open spaces show their main agents and status, with blocked agents first. Open jumps to that terminal and Open space switches to the project. This needs one Herdr window. The top totals come from Rusti and can also include helpers. Use All agents and Ctrl+G for requests, errors and unseen results, then Enter to focus. KI-Cockpit opens the local web app at 127.0.0.1:9317. No prompt or approval is sent.
- **Projects.** Save a folder, a workspace name and apps in Desk. Select the workspace in the project launcher. Enter returns to an occupied workspace or starts the preset on an empty one. Ctrl+1 through Ctrl+9 explicitly start one app again, even if it is already open. This cannot recover unsaved documents. Foot, VS Code and xdg-open are optional.
- **Clipboard.** Ctrl+G cycles All, Text, Links and Images. Ctrl+F pins and Ctrl+S filters pins. Snippets are explicitly saved plain text, separate from clipboard history. Avoid sensitive data. Copy requires wl-copy.
- **Settings.** Choose up to six quick actions. A blank city disables weather. A saved city triggers an [Open-Meteo](https://open-meteo.com/en/docs) lookup when Today opens or refreshes. The city goes to [geocoding](https://open-meteo.com/en/docs/geocoding-api) and coordinates to the forecast service. The first matching location is shown. No automatic location detection.
- **Shortcuts.** Remap an existing Rusti binding. Umbriel validates the file before replacement and the previous file is saved as `umbriel.before-desk.toml`. Log Out in the launcher requires Enter then Ctrl+Enter within five seconds. Esc cancels.
- **Displays.** Save the selected modes and position in Control Center. On reopening Displays Rusti matches the output names and advertised modes. Test the proposal and keep it within 15 seconds. No automatic mode change on hotplug. Connector names alone cannot always distinguish two monitors.
- **Local files.** Tasks, snippets, reminder inbox, project presets, display profiles and settings use separate private JSON files under the Rusti XDG state folder. Existing projects in config.toml and the iCloud agenda are read separately.

If Rusti cannot report its agent status, **Agents** removes stale shortcuts and shows a retry message. The next poll starts four seconds after the last request finishes. Leaving the page cancels the refresh cycle.

If a snooze is interrupted, retry it in Today. Desk reuses the saved time even after a restart. If two reminders with the same title would fall in the same minute, the second takes the next free minute. The private file `desk-snoozes.json` stores the reminder fingerprint and target time during the update.

Reminder delivery continues even if Desk cannot read or save its inbox. The calendar reports incomplete history. A malformed private inbox is preserved as `reminder-inbox.json.invalid` in the Rusti state directory before a replacement is written. Existing backups and files with unsafe permissions are left untouched. In that case, check the inbox before expecting new entries in Desk. The rest of Today stays accessible.

## Keyboard navigation

With the bundled session bindings, press `Super+Ctrl+O` to open Control Center. Press `F6` for the first visible button on the bar, or `Shift+F6` for the last one. Press `Esc` to get back to the app you were using. A hidden bar stays hidden. See **Desk → Shortcuts** for the key guide and the bindings on this machine.

| Where | Keys | Action |
|---|---|---|
| Control Center | `Tab`, `Shift+Tab` | Move between controls. Arrow keys adjust a focused slider. |
| Control Center overview | `Alt+S`, `Alt+E`, `Alt+P` | Open Settings, Customize or Session and devices. |
| Control Center overview | `Alt+A`, `Alt+D` | Open Audio or Rusti Desk. |
| Focus, Quiet mode, Caffeine | `Shift+F10` or `Menu` | Choose a duration. The ordinary button still toggles immediately. |
| Detail pages | `Alt+Left` | Use the page's Back button. `Esc` closes the panel. |
| Bar | Arrows, `Tab`, `Shift+Tab`, `Home`, `End` | Move between available buttons or go to either end. `Enter` and `Space` activate the current one. |
| Bar | `F6` | Return to Control Center. |
| Dock and tray icons with menus | `Shift+F10` or `Menu` | Open the menu. Use `Tab` or `Shift+Tab` inside it. `Esc` returns to the icon while it is still available. |
| Launcher | `Super+Space`, then arrows or `Page Up` and `Page Down` | Open search and move through results. `Alt+Home` and `Alt+End` go to the first and last results. Plain `Home` and `End` move the text cursor. |
| Launcher | `Tab`, `Shift+Tab` | Change sources while keeping focus in the search field. |
| Rusti Desk | `F6` or `Shift+F6` | Move between the sidebar and the last available control on this page. Use arrows to choose a page and `Enter` to activate it. |

To confirm Log Out, Restart or Power Off, release the activation key and press it again. Holding `Enter` or `Space` only asks for confirmation.

If a monitor disconnects, Umbriel may put the app you were using on another workspace. Open Control Center on the remaining monitor, press `F6`, then use the arrows to find the workspace by its window count. Press `Enter` to switch to it.

Focus rings use the theme foreground and stay inside the controls. To reduce motion, disable **Animations** in Settings. Desktop cards and notification banners stay out of the keyboard path. Open notification history under **Session and devices → Notifications** to use actions on saved notifications.

When Rusti loses confirmation that the session is active and unlocked, it closes open shell panels and releases bar focus. It suppresses banners until it can confirm the session again. Notifications stay in history and do not replay on unlock.

Rusti exposes control names, button states and the selected search result through GTK. The launcher's extra spoken cue on a keyboard move uses just the position for clipboard and note results. A screen reader can still inspect text displayed on screen. Use the existing privacy controls before sharing a screen.

### Testing accessibility

Build the release binaries and run the following command on a host with Umbriel, a render node, foot, xkbcli, GTK, AT-SPI 2, the Python D-Bus and GObject bindings, and the dependencies of the Control Center tests.

```sh
python3 -I scripts/check-geometry-motion.py --accessibility
```

This uses a temporary home, a headless output and a private accessibility registry. It checks virtual key presses and the actual names, focus and states exposed over AT-SPI. It replaces a notification while Dismiss has focus, changes a simulated audio sink and checks that locking clears visible banners. A private login service records power requests without executing them.

Add `--focus-cycles 50` to open and dismiss each of the three surfaces 50 times. A terminal checks for lost or stray keystrokes, including during incoming notifications. The same run disconnects the focused virtual display, selects the relocated terminal by keyboard and checks input again after reconnecting. This requires Umbriel's virtual output commands. Test speech and reading order separately with a screen reader on a real seat.

## Project tasks

Open **Desk → Tasks** or run `rusti-desk --tasks`. Today shows the first four open tasks. Expand **Project, folder and context note** to add details. Refresh to see changes made while Desk was open.

- Select a title to open one Foot window in the specified folder (default: home). **This sends the title, project, note filename and note text to the configured agent**. Check the note before opening. Adding or listing tasks never starts the agent. Leave out sensitive data.
- The default uses Claude Code in print mode with safe mode, no built-in tools, strict MCP configuration and no session persistence. It receives the latest note on standard input, summarizes the state, suggests one step and waits. Type a follow-up to ask about the same snapshot. Enter on an empty line closes the window. Only **Done** removes the task. Double-clicking a task or opening it again in the same Desk instance while the terminal is running cannot start another window.
- Use absolute paths without symbolic links. Choose a nonempty UTF-8 note up to 64 KiB, owned by you in a directory you own, without group or public write access. Opening rechecks the task, folder and note. A missing note stops the launch. Tasks without a note use their title.

Headless examples (the folder and file must already exist)

```sh
rusti-desk --add-task "Review release checklist" --project Atlas \
  --folder "$HOME/Projects/Atlas" --context "$HOME/Notes/Atlas.md"
rusti-desk --add-task "Order supplies"
rusti-desk --list-tasks
rusti-desk --list-tasks --json
```

Use argument arrays in integrations. The title is required, all three details are optional. A duplicate title within the same project (ignoring case and repeated spaces) returns a nonzero exit status. If the store is busy, retry later. The GUI and CLI share Desk’s lock and private `desk-tasks.json` in the Rusti state directory. Existing text entries stay intact. JSON output always returns objects with `title`, `project`, `folder` and `context`. Empty fields are empty strings. The list stores up to 64 tasks and 64 KiB total. Back up the file before switching to an older Desk that only understands strings.

To use another read-only agent, create a private `desk-task-agent.json` (mode 0600) in the Rusti configuration directory. Supply a JSON argument array starting with an absolute executable path, for example `["/opt/example/bin/brief", "--read-only"]`. No shell expansion occurs. Desk starts the command in the task folder for each turn. The command receives instructions and one JSON line with the title, project, note filename, text and recent dialogue on standard input. Return plain text on standard output within 120 seconds. Use only a trusted program. Custom commands control their own permissions, network access and retention.

## Recovery

Open **Recovery → Settings history** with `rusti-desk --recovery`. Use **Back up now** for a manual checkpoint. Choose a version to compare it with the current configuration. **Restore…** shows one change for confirmation. Desk requests a reload after saving. To undo, pick **Before restore** and restore that key again. A conflicting edit requires a refresh. Recovery needs a valid local `config.toml` and a matching `rustictl`. Use **Versions** separately to change the installed shell.

The shell saves selected settings after a clean start and successful reload when they differ from the latest entry. Each configuration path has 32 slots. You can save up to 30 manual backups. Automatic cleanup leaves manual backups alone and keeps the most recent undo copy. Older histories with 31 or 32 manual backups stay intact. If there is no room for an undo copy, restoration waits until you delete a backup.

Use **Delete backup…** to remove a single entry or **Clear history…** to review the whole list. In a mixed history, **Keep manual** removes only automatic and undo entries. **Delete all** also removes manual backups. Deletion requires confirmation and stops if the history changed since the preview. It leaves current settings and saved sessions intact. Automatic backups continue if enabled.

Private local history lives under `$XDG_STATE_HOME/rusti/recovery/` (normally `~/.local/state/rusti/recovery/`). The shell checks the history, writes and syncs the undo copy and its directory, then replaces the configuration in one atomic rename. Failure to save the undo copy stops the restore. If the final directory sync fails after replacement, check the current setting before retrying. File checksums detect accidental changes. A damaged history or an unsafe path blocks restoration. Keep an independent backup for disk loss.

History covers the color profile, bar width and opacity, dock icon size, animation switch, duration and intensity, quick controls (including timer labels), fullscreen Quiet, battery warnings, threshold and power saving, indicator duration, volume and brightness steps and volume limit. Custom CSS, app rules, commands, projects, other files and activity history stay outside this set. To stop automatic backups while keeping manual and undo copies, add this section to `config.toml`:

```toml
[recovery]
automatic = false
```

The following commands work without a running shell. Use a snapshot ID from `entries` and the top-level `revision` from the latest list. The last command writes one setting. Desk also requests a live reload when you use its Restore button.

```sh
rustictl recovery save
rustictl recovery list
rustictl recovery restore bar.width --snapshot "$snapshot_id" --expect "$revision"
```

To delete entries from the command line, review a fresh list and use its top-level `history_revision` for each action. This value tracks the history file. The `revision` above tracks the configuration. The CLI acts immediately, without a confirmation dialog.

- `rustictl recovery forget --snapshot "$snapshot_id" --expect-history "$history_revision"` deletes one entry.
- `rustictl recovery clear --expect-history "$history_revision"` keeps manual entries. Add `--include-manual` to remove them too.

### Saved sessions

Open `rusti-desk --sessions` and choose **Save session**. Up to eight sessions fit in `desk-sessions.json` in the Rusti state directory (64 KiB total, up to 64 workspaces and 32 apps per workspace). Desk records workspace names or output and number, project references, installed app IDs and checksums. Names and IDs may be sensitive. **Forget…** removes an entry and leaves open windows alone. There is no background collection or automatic launch at login.

Choose **Review…** and confirm one workspace at a time. Desk returns to an occupied project or starts its current, verified preset on an empty workspace. Other workspaces use the matching installed desktop entries. Capture skips unrecognized or ambiguous applications and workspaces with duplicate names. If a running window could belong to more than one app, Desk asks you to check that workspace before resuming. Apps already detected elsewhere stay in place. Desk shows when it will create a named workspace and rechecks the plan at confirmation. A missing output for a numbered workspace, conflicting name, removed or changed app, edited preset or missing or symlinked project folder blocks the affected action. A repeated click while the dialog is open has no effect. Refresh and check the target before saving a replacement.

This restores launch targets. Umbriel and each app determine final placement and startup behavior. Desk saves no window titles, document contents, unsaved edits, window positions, command lines or agent conversations. Apps can reopen their own documents.

## Rusti Spaces

Open **Desk → Spaces** or select a named project in the launcher and press **Ctrl+I**. This only inspects the project. Use **Manage projects** to add a preset. The list also includes named projects from the launcher configuration. Unnamed shortcuts keep working in the launcher. Resolve duplicate workspace names before opening them from Spaces.

- **Open space** starts the configured apps in the project folder. **Resume** switches to an occupied workspace without reopening the apps. Desk alone does not count as a project window. The short launch guard also covers windows that are still opening. Use **Focus** to jump to one window. This does not restore unsaved documents.
- **Next step** saves one line of up to 360 characters with **Save** or Enter. Save an empty line to clear it. Unsaved drafts survive switching projects while Desk stays open. Branch previews read local Git metadata directly with a 750 ms time budget. A linked worktree must point back to this checkout. Previewing a branch runs no Git hooks or file monitor.
- **Agents** lists the local Herdr group, with requests for attention first. Automatic matching resolves symbolic links and requires an exact, unique directory. A missing folder or nested checkout cannot match its parent. Only a group without any folder can match by workspace name. Starting apps still requires a folder without symbolic links. If names or paths differ, select the group and press **Apply**. **No group** disables matching. A saved group that disappears or changes identity stays disconnected until it returns or you change the selection. The launcher's same-name count is only a hint.
- **Open group** and an agent's **Open** require a single Herdr window. Desk rereads group, folder and agent identity immediately before switching. It compares process, application, workspace and title for a selected project window. Refresh if the target changes. Herdr and Umbriel accept only an ID at focus time, so an ID could still change between verification and focus. It sends no prompt or approval. Window and agent details refresh every four seconds on the open page. If Herdr is offline, projects and notes still work.
- **Local data.** Explicitly saved notes and group preferences live in the private file `desk-spaces.json` under the Rusti state directory. Each entry belongs to a workspace name and folder. Removing a preset leaves its entry available if you recreate it. Clear the note and select **Automatic** before removal to discard a saved link and text. Keep secrets out of notes. Window titles, agent output and live status are never written to this file.

Use `rusti-desk --spaces` to show the page or `rusti-desk --space="Atlas"` to inspect a particular project. `rustictl open-space -- "Atlas"` starts or resumes it directly. The shell accepts one exact workspace name and resolves the commands locally from the same sources as the launcher. Desk also sends a SHA-256 revision with the name, covering all arguments. The daemon checks the active definition and reads both project sources again before switching. Refresh Spaces after edits. A project can have only one pending start, with a four-second timeout and a ten-second guard for late windows. Install the matching shell, CLI and Desk script together.

## Universal launcher

Open the usual app launcher with **Super+Space** or **Alt+Space**. **All** starts with the most used apps. Type to bring apps, open windows, project names and workspaces, agents, file names and opted-in note titles into one list. The label on the right identifies the source. Use the arrow keys to select a row. Enter performs the action shown at the bottom. A selection made with the keyboard stays on its target when slower results arrive. Ctrl+C copies a selected file path if no query text is selected, and Ctrl+Enter opens its parent folder. A calculation like `12*3` copies the answer on Enter.

A complete name takes priority over a prefix, a word in the details and a spelling correction. Usage breaks ties between apps. Letter omissions, insertions, replacements and adjacent swaps work for words of at least four letters. Long names can match two edits. **Close match** marks a close match. Shortcuts such as `ffx` for Firefox still work.

- **Files.** A search word of at least three characters starts a delayed local `plocate` lookup. The default tab uses short name fragments and checks the full query locally. A miss can trigger additional bounded lookups for a single typo in a word of at least six letters. For example, `ProjecPlan` finds `ProjectPlan.pdf`. Search coverage depends on the system index and `launcher.file_dirs` (home by default). No extra index is created. Hidden paths stay out of **All**. Use `f ` for arbitrary literal terms, paths or explicit hidden-file settings. An incomplete search is flagged in the footer.
- **Privacy.** Note names are searched only under configured `launcher.note_dirs`. The combined view does not read note bodies or query clipboard history. Lookup fragments may be visible locally as arguments of the running `plocate` process. Rusti keeps no query history. Use `n ` for note contents and `c ` for clipboard history.
- **Scope.** Type `a ` for apps only, `w ` for windows, `p ` for projects, `ag ` for agents or `> ` for system actions. The space after the prefix matters. Click the first tab to return to **All**. Only focus, quiet mode, caffeine, Control Center and workspace overview are offered as direct toggles in **All**. Session actions remain in their own tab.

## Application profiles and focus

Open Control Center with `Super+Ctrl+O`. **Caffeine** and **Lid Awake** are together on the third row. Caffeine blocks idle sleep. **On · App** means an application profile holds the idle lock on its own. A timer shows its end time. If an app still holds the lock when that timer ends, the label changes to **On · App**. Lid Awake controls sleep on closing the laptop. Both can also change when automatic laptop profiles switch between Desk and Travel.

Open **Rusti Desk → Profiles**. Choose **Add profile** and select an open window’s application ID, or type the exact ID yourself. Choose **While focused** for a game or video player. **While any window is open** also covers minimized windows and other workspaces. This is useful for a presentation app. Closing its last window ends the rule, even if a background process keeps running. An app launched by a game library may have a separate ID and need its own rule. An ID is a convenience hint supplied by a window. It does not prove which app is running or whether playback or recording is active.

Each rule can pause Rusti banners, hide the next event in the clock tooltip, hide the bar on all monitors, or ask the system to stay awake. Matching rules combine. A crash removes a rule as soon as the window disappears from Umbriel. The last request for each effect releases it. A manual idle timer continues to run independently. Toggling the bar, quiet mode or the idle lock can override a current automatic request. To recover a hidden bar, use the bar shortcut or run `rustictl toggle bar`. Recognized screen sharing and Rusti capture retain their own privacy guard. A deliberately opened calendar or history still shows its contents.

**Focus** pauses banners and hides the next event in the clock tooltip. History remains available without replaying suppressed banners later. Click **Focus** beside the clock in Control Center to toggle it. Right-click it or use Shift+F10 for a duration. **Quiet mode** only controls notifications. Desk offers 25, 50 and 90 minutes plus an untimed switch. The launcher includes **Toggle Focus**. Changing the timer replaces the old deadline. Ending focus leaves matching app rules in effect. Focus ends when the shell stops. Rules persist.

```sh
rustictl focus on --minutes 25
rustictl focus on
rustictl focus off
rustictl toggle focus
rustictl status --json
rustictl reload-profiles
```

The optional duration accepts 1 through 1440 minutes. The JSON status reports the remaining time, rule counts, requested effects, effective quiet and idle state, and profile errors. It contains no profile names or window titles. The system idle service must accept a request for it to have effect. Lid settings are independent.

Desk saves up to 64 profiles in `$XDG_STATE_HOME/rusti/desk-profiles.json` (normally `~/.local/state/rusti/desk-profiles.json`). Use a private regular file owned by the user with mode 0600. The optional [starter list](../config/desktop-profiles.json) enables keep-awake for focused mpv and VLC windows. Steam, OBS, Zoom and Godot examples are initially disabled. IDs match ASCII letters without regard to case. Wildcards, duplicate IDs and executable fields are rejected. Desk requests a reload after saving. Use `rustictl reload-profiles` after external edits. Invalid edits leave the accepted rules active until restart or the next successful reload. No file means no automatic rules.

If the profiles are unreadable, malformed or unsafe, Rusti hides live previews, next-event clock titles and notification banners until a successful reload. Control Center shows a warning. Fix the file and run `rustictl reload-profiles`. A missing optional file is valid. An invalid first load of the configuration or theme triggers the same protection until a valid load. Correct both files and run `rustictl reload`. A later rejected edit retains the last valid configuration. Explicitly opened history and calendar pages may still show private content.

After building both release binaries, run `python3 -I scripts/check-desk.py` and `python3 -I scripts/check-geometry-motion.py --profiles`. The latter runs an isolated compositor, two overlapping app profiles, a simulated crash and a one-minute timer. Run `python3 -I scripts/check-geometry-motion.py --previews` to test startup privacy, recovery and preview revocation.

## Local versions

The local installation uses `/usr/local/lib/rusti/desktop/releases/<name>` and one current symlink shared by rustid and rustictl. Login scripts, system packages and existing theme files are outside this switch. The Desk helper and version tools are installed independently. Open **Versions** in the sidebar or via Settings. **Running now** identifies the process attached to this session’s control socket. **Next start** identifies the selected pair. **Previous selection** is the verified rollback opportunity, which can differ from the last running shell. The 12-character build ID comes from the SHA-256 digest of rustid. The full digests of both installed files appear in the JSON report. Switching the link changes the CLI immediately. The running process continues until exit. A full logout closes applications, so save work first.

**Before switching**, check whether the target accepts your settings. An older build may fall back to defaults, enabling previews, unmuting apps or using a different lock command. Desk warns and copies your existing `config.toml` and `theme.toml` into a new private `before-switch-*` directory under the Rusti state folder before requesting authorization. It cancels the switch if the backup fails. The backup remains available even if authorization is denied. Other users' files, state and styles are outside that backup. The privileged CLI warns without reading or copying user files. Back them up separately for a CLI switch. Neither path attempts to run a target as root to check compatibility.

To stage a future trusted local build, review the source, run the tests and build both programs. An administrator can run the following from the source directory with a fresh version name.

```sh
cargo test --workspace --locked
cargo build --release --bins --locked
sudo /usr/local/sbin/rusti-stage VERSION "$PWD/target/release"
/usr/local/sbin/rusti-version list
sudo /usr/local/sbin/rusti-version select VERSION
```

Replace VERSION with a name beginning with a digit. The manager runs with system Python 3.11+ in isolated mode. Run status as your own user so it can identify the current session on Linux. An unreachable or unidentifiable daemon is reported as unavailable. The package version from rustictl --version alone cannot distinguish builds.

```sh
rusti-version status
rusti-version status --json
rusti-version rollback --dry-run
```

Choose **Roll back…** in Desk or use `sudo /usr/local/sbin/rusti-version rollback` to select the previous pair for the next start. This is system-wide. A second rollback reverses the selection. For scripts, add `--expect CURRENT --target PREVIOUS` to reject a stale choice. Re-selecting the same build preserves the fallback. Without a recorded predecessor, use `select` with an explicitly chosen installed name. After login check `rusti-version status` and `rustictl doctor`. Keep the separate recovery login.

The helper serializes changes, checks both binaries against their local manifest and writes the destination’s rollback record under `history/` before atomically replacing `current`. A damaged current build can be replaced, but is not saved as a rollback target. The helper never downloads or starts a release. Local checksums detect damage, not the authenticity of a publisher. The switch leaves configuration, data, Desk, session scripts and the operating system unchanged. A build requiring different data or settings needs a separate recovery plan.

Run `python3 -I scripts/check-local-versions.py` as a regular user to exercise switches, rejection and interruption cases on synthetic releases in a temporary directory.
