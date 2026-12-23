# Rusti Desk · 0.3.0-beta.1

Open the grid next to Settings in Control Center, launch **Rusti Desk** from the app list, or run `rusti-desk`. The sidebar remains 36 logical pixels wide by default. Desk runs only while its window is open. It uses Python 3.11+, PyGObject and GTK 4.16+. The shell itself has no additional dependencies.

## Install Rusti Desk

After [building Rusti](../README.md#build-and-install-from-source), make sure the session can find `rustictl` and `rusti-desk` on its `PATH`. For a per-user installation with `~/.local/bin` on that path, run these commands from the repository root. They replace any previous user copies of the helper and its menu entry.

```sh
/usr/bin/python3 -I scripts/check-desk.py
install -Dm755 scripts/rusti-desk "$HOME/.local/bin/rusti-desk"
install -Dm644 scripts/rusti-desk.desktop "${XDG_DATA_HOME:-$HOME/.local/share}/applications/rusti-desk.desktop"
```

The check uses temporary data. The helper needs GTK 4 introspection bindings available to `/usr/bin/python3`. Herdr integration is optional. The KI-Cockpit button requires a separately installed local dashboard.

## Everyday use

- **Notifications.** Opening the history leaves unread counts intact. Use Unread, Mark all read or Dismiss group. Group actions only affect the displayed revisions. An unread critical alert moves up and has priority over ordinary old messages in the 50-entry memory buffer. The most recent ten entries remain eligible even if older entries are all critical. Stopping Rusti clears this buffer.
- **Presentation.** Rusti suppresses pop-ups during its recordings and while a recognized screen stream is running. It never replays them afterward. This only covers Rusti notification cards. Use Quiet mode before sharing when the capture method is unknown. A deliberately opened calendar, history or clipboard remains visible.
- **Today.** View the local calendar snapshot and tasks, complete a delivered reminder or snooze it for ten minutes, rounded up to the next minute. Refresh to see changes. Delivery keeps the last 64 outstanding reminders locally, including quiet hours. Completing a reminder clears it from Desk. Notification history stays independent.
- **Agents.** The page refreshes every four seconds while visible. With the standard Herdr integration, open spaces show their main agents and status, with blocked agents first. Open jumps to that terminal and Open space switches to the project. This needs one Herdr window. The top totals come from Rusti and can also include helpers. Use All agents and Ctrl+G for requests, errors and unseen results, then Enter to focus. KI-Cockpit opens the local web app at 127.0.0.1:9317. No prompt or approval is sent.
- **Projects.** Save a folder, a workspace name and apps in Desk. Select the workspace in the project launcher. Enter returns to an occupied workspace or starts the preset on an empty one. Ctrl+1 through Ctrl+9 explicitly start one app again, even if it is already open. This cannot recover unsaved documents. Foot, VS Code and xdg-open are optional.
- **Clipboard.** Ctrl+G cycles All, Text, Links and Images. Ctrl+F pins and Ctrl+S filters pins. Snippets are explicitly saved plain text, separate from clipboard history. Avoid sensitive data. Copy requires wl-copy.
- **Settings.** Choose up to six quick actions. A blank city disables weather. A saved city triggers an [Open-Meteo](https://open-meteo.com/en/docs) lookup when Today opens or refreshes. The city goes to [geocoding](https://open-meteo.com/en/docs/geocoding-api) and coordinates to the forecast service. The first matching location is shown. No automatic location detection.
- **Shortcuts.** Remap an existing Rusti binding. Umbriel validates the file before replacement and the previous file is saved as `umbriel.before-desk.toml`. Log Out in the launcher requires Enter then Ctrl+Enter within five seconds. Esc cancels.
- **Displays.** Save the selected modes and position in Control Center. On reopening Displays Rusti matches the output names and advertised modes. Test the proposal and keep it within 15 seconds. No automatic mode change on hotplug. Connector names alone cannot always distinguish two monitors.
- **Local files.** Tasks, snippets, reminder inbox, project presets, display profiles and settings use separate private JSON files under the Rusti XDG state folder. Existing projects in config.toml and the iCloud agenda are read separately.

## Local versions

The local installation uses `/usr/local/lib/rusti/desktop/releases/<name>` and one current symlink shared by rustid and rustictl. Login scripts, system packages and existing theme files are outside this switch. The Desk helper and version tools are installed independently. Use Settings to select a staged pair for the next login. Switching the link changes the CLI immediately. The running process continues until exit. A full logout closes applications, so save work first.

To stage a future trusted local build, review the source, run the tests and build both programs. An administrator can run the following from the source directory with a fresh version name.

```sh
cargo test --workspace --locked
cargo build --release --bins --locked
sudo /usr/local/sbin/rusti-stage VERSION "$PWD/target/release"
/usr/local/sbin/rusti-version list
sudo /usr/local/sbin/rusti-version select VERSION
```

Replace VERSION with a name beginning with a digit. Use the same select command with the previous name to roll back. Verify the running process after login using rustictl doctor and compare the executable in /proc to the selected build. Retain the fallback login. The version manager checks a local integrity manifest. It never downloads software or authenticates an unknown publisher.
