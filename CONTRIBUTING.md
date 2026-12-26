# Contributing to Rusti

Pick an item from the [roadmap](ROADMAP.md) and check the linked [issues](https://github.com/nerdislb/rusti-shell/issues) for ongoing work. For a new bug, describe the expected and actual behavior, a minimal reproduction, the affected version and whether it happens with motion disabled. Use synthetic examples instead of personal configuration or full logs.

## Work on a small change

1. Start a focused branch from an up-to-date `main`. Keep unrelated cleanup separate.
2. For a behavior change, reproduce it with a failing test before implementing the fix. For documentation, check links and exercise the commands that are safe to run locally.
3. Keep GTK updates on the UI thread, bound external calls and cancel obsolete work. Use a private D-Bus and temporary state for service tests. Do not claim names on the desktop bus or change real hardware in automated tests.
4. Write code and documentation in English. Do not commit credentials, account identifiers, network names, local home paths, clipboard contents or notification text from real sessions.

## Run the headless checks

Use the [build requirements](README.md#build-and-install-from-source) plus Git with `worktree add --orphan`, rustfmt, Clippy, `dbus-daemon`, Python 3.11+ with PyGObject and GTK4 introspection, Bash, coreutils, `jq`, `flock`, `busctl` and `desktop-file-validate`. The [CI workflow](.github/workflows/ci.yml) lists the exact runner packages and Rust toolchain.

From the repository root, run these checks in a subshell so isolation settings do not leak into your terminal:

```sh
(
  set -eu
  unset WAYLAND_DISPLAY DISPLAY UMBRIEL_SOCKET RUSTI_CONTROL_SOCKET
  export DBUS_SESSION_BUS_ADDRESS=disabled: DBUS_SYSTEM_BUS_ADDRESS=disabled:
  cargo fmt --all -- --check
  /usr/bin/python3 -I scripts/check-ai-usage.py
  /usr/bin/python3 -I scripts/check-install-rollback.py
  /usr/bin/python3 -I scripts/check-desk.py
  /usr/bin/python3 -I scripts/check-recovery.py
  /usr/bin/python3 -I scripts/check-local-versions.py
  /usr/bin/python3 -I scripts/check-updates.py
  /usr/bin/python3 -I scripts/check-m4-session.py --fixtures-only
  /usr/bin/python3 -I scripts/check-osd-rapid.py --fixtures-only
  /usr/bin/python3 -I scripts/check-popup-blur.py --fixtures-only
  /usr/bin/python3 -I scripts/check-geometry-motion.py --fixtures-only
  cargo clippy --workspace --all-targets --locked -- -D warnings
  cargo test --workspace --locked
)
```

The fixtures skip only Umbriel's real configuration validator. With Umbriel 1.1 installed, run `/usr/bin/python3 -I scripts/check-m4-session.py` for that check too. This is still not a login test.

For changes to Recovery, build with `cargo build --release --workspace --locked`. Run `/usr/bin/python3 -I scripts/check-recovery-writes.py` on Linux with `strace` and permission to trace child processes. It uses temporary configuration and state directories to simulate disk-full errors and process termination at each write, sync and rename. It reopens the files with a fresh process and checks undo. Testing physical power loss requires separate equipment.

Run `/usr/bin/python3 -I scripts/check-geometry-motion.py --recovery` with the local compositor dependencies and Foot. It checks automatic history, cleanup, single-key restoration, unavailable launch targets and two rounds of workspace launches on an isolated display. The GTK navigation and cancellation test in `scripts/check-desk.py --gtk` also requires an isolated display and private bus.

For shell changes, build the release binaries and run `/usr/bin/python3 -I scripts/check-m4.py` with the local compositor dependencies, including Pillow and `grim`. It uses a private desktop and includes a 60-second idle sample. Read the [harness limitations](docs/reference.md#isolated-dev-harness-and-acceptance-gates) before using other scripts: a nested display does not necessarily isolate system services or audio. A nested lock does not secure the host. Test real login, lock and suspend only with explicit approval, a local recovery console and a fallback login. See the [session guide](session/README.md).

An idle sample does not show slow growth. After changing popups, images, services or animations, run `/usr/bin/python3 -I scripts/check-memory.py --only NAME` for the action you touched. It repeats that action 400 times on a private desktop and fails if private or shared memory, including swap, keeps growing. Without `--only` it measures every action (about 40 minutes). `--only mixed` rotates through all of them and limits the footprint of a long session, but is too coarse to rule out a leak in a single action. Use `--bin DIR` to compare two builds.

## Submit and track progress

- Review the diff, run `git diff --cached --check` on staged changes and open a pull request against `main`. Link the issue, describe user-visible effects, and list checks run, skips and remaining risks. Use sanitized screenshots only.
- Request independent review. Resolve blocking findings and check the CI run for the final commit. Report real hardware results separately from fixture results.
- When the acceptance criteria are met, update the corresponding checkbox in [ROADMAP.md](ROADMAP.md) and close the linked issue on merge. Keep milestone assignments and the offline plan in sync.
- Add user-visible changes to **Unreleased** in [CHANGELOG.md](CHANGELOG.md). Move them under a dated version heading when that version ships.


## Optional integration tests

Run `/usr/bin/python3 -I scripts/check-icloud.py` with PyGObject, ICalGLib 4.0 and defusedxml installed. The fixtures simulate calendar responses and need no account. Run `/usr/bin/python3 -I scripts/check-updates.py` to test package update handling with simulated commands.
