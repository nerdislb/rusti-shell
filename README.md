# Rusti

**A Linux desktop shell for the Umbriel Wayland compositor, built with Rust, GTK 4 and Layer Shell.** A 36-pixel sidebar keeps workspaces, pinned apps and status indicators within reach. Open the launcher or Control Center when you need more room.

[Build from source](#build-and-install-from-source) · [User guide](docs/reference.md) · [Roadmap](ROADMAP.md) · [Contributing](CONTRIBUTING.md) · [Report a bug](https://github.com/nerdislb/rusti-shell/issues) · [MIT](LICENSE)

> **Public beta · [v0.3.0-beta.1](https://github.com/nerdislb/rusti-shell/releases/tag/v0.3.0-beta.1)**
> This is a source release for testing. Keep a working login available. External monitor hotplug, real-device volume mixing and multi-day use still need wider testing.

<p>
  <img src="docs/images/control-center-demo.png" width="37%" alt="Rusti sidebar and Control Center with volume and brightness sliders">
  <img src="docs/images/launcher-demo.png" width="60%" alt="Keyboard launcher showing four example project shortcuts">
</p>

*Control Center and project launcher running on a virtual Umbriel display with demo projects and simulated audio.*

## What you can do

- **Plan your day in [Rusti Desk](docs/desk.md).** Check your agenda, snooze reminders, open project workspaces and see which Herdr agents need a response. The optional companion runs only while its window is open.
- **Stay on the keyboard.** Find an app, switch windows, calculate, search a folder or open a project on its own workspace.
- **Manage your desktop.** Adjust volume, brightness and power profiles, review notifications or switch between Mist, Ink, Sage and Ember.
- **Choose what appears.** Pin apps, collapse groups and add custom widgets. Optional integrations include local notes, read-only iCloud calendars and coding agent status.

## Build and install from source

On Linux, install a current Rust toolchain with Cargo (edition 2024), a C toolchain, `pkg-config` and the development files for GTK 4.16+ and `gtk4-layer-shell`. Native panel blur needs GTK 4.24+ and compositor support. To build this beta in a new directory, run the following commands.

```sh
git clone --branch v0.3.0-beta.1 --depth 1 https://github.com/nerdislb/rusti-shell.git
cd rusti-shell
cargo build --release --bins --locked
target/release/rustictl --version
```

Cargo builds the shell and command-line client. For the grid button in Control Center, [install the optional Rusti Desk helper](docs/desk.md#install-rusti-desk) separately.

To stage both binaries without replacing a running installation, use a fresh directory. These commands do not start a daemon, change your configuration or register a login:

```sh
(
  set -eu
  root="$HOME/.local/opt/rusti"
  mkdir -p "$root"
  dest=$(mktemp -d "$root/build.XXXXXXXX")
  install -m 755 target/release/rustid target/release/rustictl "$dest/"
  "$dest/rustictl" --version
  printf 'Staged binaries: %s\n' "$dest"
)
```

For versioned updates, full rollbacks, data-loss risks, running-executable verification (`scripts/verify-rusti-install.sh`), and same-workload comparisons, follow the [installation, updates and rollback guide](docs/install-update-rollback.md). For development, use the [nested harness](docs/reference.md#isolated-dev-harness-and-acceptance-gates). For a separate login, follow the [session guide](session/README.md), including the prerequisites and recovery checks. Make the selected binaries available on that session's trusted `PATH`. Keep the previous directory and a working fallback login. Do not start a second shell in your current session. Notification history lives in memory and will not survive a daemon restart.


## Try it without replacing your desktop

After building, run these checks from the repository root. They use test data and leave your login configuration alone. See the [test prerequisites](CONTRIBUTING.md) first.

```sh
cargo test --workspace --locked
/usr/bin/python3 -I scripts/check-m4-session.py --fixtures-only
```

With Umbriel, a compatible render node and the [headless test dependencies](docs/reference.md#runtime-and-test-dependencies), run `/usr/bin/python3 -I scripts/check-m4.py` to exercise the shell on a virtual display. Read the [hardware caveats](docs/reference.md#isolated-dev-harness-and-acceptance-gates) before trying the interactive nested desktop.

## More information

- [Configuration and commands](docs/reference.md) · [Example settings](config/config.toml)
- [Session setup](session/README.md) · [Hardware checklist](docs/real-seat-validation.md) · [Recovery](docs/install-update-rollback.md)
- [Changelog](CHANGELOG.md) · [Automated checks](https://github.com/nerdislb/rusti-shell/actions)

## License

Rusti is available under the [MIT License](LICENSE). The three service icons retain their [LobeHub license and attribution](crates/rusti-ui/src/widget_dashboard/logos/LICENSE.md). Product names and trademarks belong to their respective owners.
