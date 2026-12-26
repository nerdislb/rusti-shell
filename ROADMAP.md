# Rusti roadmap

[Overview](README.md) · [Changelog](CHANGELOG.md) · [Contributing](CONTRIBUTING.md)

Keep the sidebar narrow and quiet. Show detail on demand, keep private data out of diagnostics and make a working login easy to recover.

**Validation:** continue daily use and the interactive workload comparison, then test the app mixer on real hardware. The first public snapshot combines features from several development milestones. Checked items are complete; the remaining goals and their acceptance criteria are included here so the plan also works offline.

## Diagnostics and stability

- [x] Add `rustictl doctor` and JSON output for daemon, outputs, configuration, CSS and notifications. Bound connection time even when the control socket queue fills up.
- [x] Check formatting, Clippy, workspace tests, the AI widget and isolated session fixtures on pushes and pull requests. Keep hardware and compositor tests separate.
- [x] Verify that failures fail the build and that checks need no personal credentials.
- [x] Test an update and rollback, distinguishing the build, installed files and running executable.

## Bar, dock and motion (in progress)

The combined changes passed isolated headless Umbriel checks, using private audio and backlight fixtures. The combined bar, dock and motion changes also passed a regular-session trial. Dock popovers triggered GDK frame-timing warnings during headless testing; check whether they recur on a physical display.

- [x] **Workspace and dock feedback**. Make focus, hover and running apps easier to distinguish without widening the bar.
- [x] **Check background blur on popups**
  Compare the Control Center, calendar and launcher against the bar on contrasting backgrounds.
  **Acceptance:** Verify the effect on the panel only, not the transparent dismissal layer. Keep text sharp and the fallback readable without blur support.
- [x] **Test volume and brightness during rapid input**
  Exercise repeated media keys, direction changes, mute, dismissal and reopening with a private audio fixture.
  **Acceptance:** The final displayed level matches the latest value. The overlay stays click-through and no frame callbacks remain active after hiding.
- [x] **Manage pinned applications from the dock**
  Add a context menu for pinning and unpinning, and let users reorder pinned apps.
  **Acceptance:** Keep the chosen order after restart. Handle missing desktop entries and avoid launching an app while dragging or opening the menu.
- [x] **Select among multiple windows of one app**
  Show when a dock icon represents several windows and let the user pick a specific one.
  **Acceptance:** Focus the selected live window, handle windows that close while the menu is open and preserve single-window behavior. Only offer previews if Umbriel supports them safely.
- [x] **Verify geometry, input release and reduced motion**
  Measure the bar and its reserved area before and after focus changes, quick open/close sequences and reloads.
  **Acceptance:** Both widths stay at 36 logical pixels in the default profile. Closing releases input immediately. Check motion disabled, rapid reopening and idle CPU after animations stop.

## AI usage and Control Center (in progress)

Put provider limits and useful device controls within reach without exposing private data.

- [x] **Open an AI usage dashboard from the bar**
  Expand the optional meter on click. Show provider usage, time windows and local reset times. Warnings default to 80% and 95%; see [configuration](docs/ai-usage.md). The click, live updates and warning states passed a private Umbriel test with synthetic readings.
  **Acceptance:** Distinguish stale, missing and zero usage. Never expose account identifiers or credentials in status or logs. Test with offline fixtures.
- [x] **Show headset charge when reported**
  The bar shows the lowest reported headset charge. The Control Center puts the percentage before the device name. The tooltip lists individual devices.
  Private BlueZ and Umbriel checks passed for missing, zero, low, full and invalid readings, disconnection and reconnection. The 36 px bar showed the same charge as BlueZ for a physical headset. Some A2DP speakers expose the same audio profiles as headphones.
  **Acceptance:** Handle reconnects and devices without battery support. Unknown charge must not look like an empty battery.
- [x] **Add per-app volume and refine output selection**
  Extend existing audio controls to individual playback streams and make the active sink clear.
  **Acceptance:** Handle disappearing streams and unplugged outputs. Never change the audio route automatically without opt-in.
- [x] **Expose supported power profiles and media controls**
  Check available power profiles and media player capabilities before showing actions.
  **Acceptance:** Reflect external changes, disable unsupported actions and recover when a player or power service disappears.

## Wallpapers and colors (in progress)

Offer optional wallpaper-based theming with a reliable fixed-theme fallback.

- [x] **Derive optional accents from the wallpaper**
  Apply coordinated accents to Rusti and Umbriel, respecting the motion preference during transitions.
  **Acceptance:** Check contrast with light and dark wallpapers. Restore the fixed theme on request and retain the last valid colors after an error.
- [x] **Add wallpaper favorites and optional rotation**
  Let users mark favorite images and opt into periodic changes within the selected collection.
  **Acceptance:** Keep manual selection available. Skip missing or unreadable files, handle an empty collection and stop scheduling changes when disabled.

## Launcher and local notes (in progress)

Keep launcher searches responsive and private as new sources are added.

- [x] **Evaluate additional launcher sources**
  Evaluate calculations, unit conversions, emoji, project shortcuts and explicit system actions.
  **Acceptance:** Support keyboard-only navigation, cancel superseded searches and discard late results after dismissal or a source switch. Do not execute arbitrary input as a command.
- [x] **Search selected local note folders on demand**
  Make note search opt-in and restrict it to folders chosen by the user.
  **Acceptance:** Keep queries and note content local and out of status and logs. Test cancellation, inaccessible paths and links that escape the selected folders.

## Daily use and recovery (planned)

Validate real sessions, hardware behavior and a repeatable recovery path.

- [x] **Keyboard navigation and accessible controls**
  Cover the bar, dock menus, Control Center, launcher, calendar and Desk with [documented shortcuts](docs/desk.md#keyboard-navigation) and private AT-SPI tests.
- [x] **Keyboard recovery and spoken feedback in isolation**
  Test held confirmation keys, input after repeated dismissals and virtual output changes. Check Quiet mode, volume, search, lock and idle speech with Orca.
- [ ] **Validate assistive technology on a real seat**
  Listen for reading order and slider values with Orca in a real session. Check the focus indicator at mixed scales across physical monitors and with user styles.
- [ ] **Validate login, locking and hardware on a real seat**
  Use a local recovery console. Test login, lock and unlock, lock before suspend, lid close and resume, Polkit, screenshots, external displays and hotplug.
  **Acceptance:** Record actual hardware results separately from fixtures. Recheck lid and suspend after relevant changes. Retain the fallback login; changing defaults or autologin requires separate approval.
- [ ] **Document installation, updates and rollback**
  Repeat installation and a full update and downgrade on a test setup. Compare memory, CPU and battery use under the same workload.
  **Acceptance:** Document reproducible steps, data-loss risks and recovery to a working login. Verify the running executable as well as installed files and record daily-use results.
- [ ] **Evaluate optional laptop controls**
  Check hardware support for docking profiles, remaining battery time, power draw and charge limits.
  **Acceptance:** Show unavailable estimates honestly. Offer charge limits only on supported hardware and never change them without an explicit user action.

## Feature backlog (not assigned to a release)

These additions can be tested independently of login and recovery.

- [x] **Rusti Settings**
  Adjust bar and dock appearance, wallpaper accents, animations, custom widgets and laptop automation in the Control Center. The editor uses the existing TOML configuration.
  **Acceptance:** Apply valid changes without restarting the shell. Preserve comments and unrelated keys. Cancel without writing, flag concurrent edits before saving and keep the last working configuration on errors.
- [x] **Local settings history and saved sessions**
  Compare and restore a single setting in [Desk Recovery](docs/desk.md#recovery). Save workspaces on demand and review each before starting apps.
  **Acceptance:** Preserve unrelated settings and a pre-restore copy. Reject stale actions. Verify a project and ordinary apps on a private desktop, including a second pass without duplicate windows.
- [x] **Local widget extensions and optional desktop cards**
  Choose independent placements in Customize. Display the date, Desk task count, notes, live text or progress. Mirror already active bar data without starting another command.
  **Acceptance:** An empty desktop by default. Keep clicks, keyboard focus and the working area free. Hide the new views on privacy changes. Drop removed entries on reload and test monitor changes.
- [x] **Notification groups and app rules**
  Group history by app, let users silence individual apps and offer automatic Do Not Disturb while the focused window is fullscreen.
  **Acceptance:** Keep unread counts and actions tied to the correct notifications. Leaving fullscreen respects the latest manual DND choice and never replays suppressed cards.
- [x] **Clipboard previews and pins**
  Extend the launcher's existing `cliphist` search with image thumbnails and pinned entries.
  **Acceptance:** Find and copy pinned items by keyboard. Load bounded previews on demand, handle deleted records and keep clipboard content out of logs, status and any separate history database.
- [x] **Low-battery warnings and optional power saving**
  Warn when the battery falls below a chosen threshold. Offer a separate opt-in power-saving action that works with Desk, Travel and Manual.
  **Acceptance:** Warn once per threshold crossing, not on every reading. Ignore unknown charge levels. Test recovery on AC and respect manual overrides. Never change charging limits.
- [x] **Coding agents**
  List agents from herdr-core in the bar and launcher, most urgent first, and jump to the selected one. Notifications are opt-in.
  **Acceptance:** Run one child process while configured and none otherwise. Keep names and titles out of status and logs. Title changes alone must not wake the shell.
- [x] **Find files and open project workspaces**
  Search file names through the existing plocate database. Projects can open several apps on their own named workspace.
  **Acceptance:** Cancel superseded searches, treat queries literally and keep them private. A second launch only switches to the workspace.
- [ ] **Screenshot card and screen recording**
  Show a card to save, edit or read text from a screenshot, and record with `gpu-screen-recorder` from the bar or by key. Automated checks use a stand-in recorder.
  **Acceptance:** Make a real recording of a region and a display, with and without sound, at display scales other than 1. Confirm that the finished files play.
- [x] **Bound memory in long sessions**
  Repeat every action hundreds of times on a private desktop and measure private and shared memory including swap.
  **Acceptance:** No single action keeps growing after warm-up. Mixed use stays under a fixed size.
