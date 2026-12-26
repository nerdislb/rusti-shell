# Installation, update and rollback rehearsal

Use a disposable local Linux account, **not** a production install. This is a
single-writer procedure for trusted local builds and private, user-owned paths.
Do not run it as root, against a package install, or over an existing login.
Keep the working fallback greeter entry, PAM, autologin policy and normal
Umbriel configuration untouched. Have a working local recovery console.
Read the [login prerequisites](../session/README.md) and [seat tests](real-seat-validation.md)
first. No snippet registers or starts a desktop.

## Checking an existing desktop installation

The rehearsal below stages four files together. For an existing system
installation made with `rusti-stage`, use the separate read-only check
`bash scripts/verify-rusti-install.sh --desktop-pair` as the logged-in user.
Add `--offline` to check just the installed files before login. This mode
defaults to `/usr/local/lib/rusti/desktop` and `/usr/local/bin`. It verifies
the two-entry manifest, links and release name used by `rusti-version`.
It excludes separately installed session helpers and Desk. A session helper
inside a pair release is an error. Without this flag the rehearsal still
requires both helpers in the manifest whenever either helper is present.

Selecting a pair immediately changes the CLI. The running daemon keeps its
existing executable until restarted. The full check reports this mismatch.
Selection does not roll back configuration or Desk. Desk backs up the
configuration before requesting a rollback. When using the administrator
command directly, make a private backup first. Review new keys against the
target build before selecting it. Older builds may ignore them or fall back
to defaults on startup, including enabling previews. A valid checksum
does not establish configuration compatibility.

## 1. Stage a release

Use Bash, GNU coreutils, cmp, awk, jq and the repository build dependencies.
Use absolute, consistent HOME and XDG paths across TTY and greeter, with
separate config and state directories. Leave `RUSTI_INSTALL_ROOT`, `RUSTI_BIN_DIR`
(verifier defaults) and `RUSTI_CONFIG_DIR` unset. Do not use custom path overrides,
symlinked install/config/state directories, nested mounts or external includes
in this rehearsal. Start with a fresh prefix, config, state and four unused
names in `~/.local/bin`. Stop on **any** error; never bypass a failed check.

Keep both reviewed checkouts. In a separate shell in the new checkout, record
`pwd -P` and the absolute path to `scripts/verify-rusti-install.sh`. In each
maintenance shell set `verify` to that absolute path. From the first checkout
run `cargo build --locked --release --bins` with the default target directory.
Record `git rev-parse HEAD`, a clean `git status --short` and the hashes below.
Set `release=build-a` for the first build. Use `release=build-b` in the second
checkout for the update. These are local labels, **not** tags. Both versions
may report the same package version. Never reuse a directory or edit it in place.

```bash
# stage
(
  set -euo pipefail; umask 077
  [[ ${release:?} =~ ^[a-zA-Z0-9][a-zA-Z0-9._-]*$ ]]
  root=$HOME/.local/opt/rusti
  [[ ! -L $root && ! -L $root/releases ]]
  mkdir -p "$root/releases"
  dest=$root/releases/$release
  mkdir "$dest"
  install -m 755 target/release/{rustid,rustictl} session/{rusti-session,rusti-session-action} "$dest/"
  cd "$dest"
  sha256sum rustid rustictl rusti-session rusti-session-action > SHA256SUMS
  cat SHA256SUMS
  ./rustictl --version
)
```

Keep a separate trusted copy of the hashes. A local manifest detects accidental
changes, not a malicious build or replacement of both files and hashes. Even
`--offline` executes the staged CLI. Inspect partial staging failures manually;
use a new label on retry.

## 2. First install only

After reviewing the templates (especially clipboard persistence and locking),
create the initial config and **non-overwriting** entry points. Never rerun
this block for an update. If interrupted, inspect partial files before retrying.

```bash
# initial
(
  set -euo pipefail; umask 077
  root=$HOME/.local/opt/rusti
  bin=$HOME/.local/bin
  cfg=${XDG_CONFIG_HOME:-$HOME/.config}/rusti
  state=${XDG_STATE_HOME:-$HOME/.local/state}/rusti
  [[ ! -L $bin ]]
  for path in "$root/current" "$cfg" "$state" "$bin"/{rustid,rustictl,rusti-session,rusti-session-action}; do
    [[ ! -e $path && ! -L $path ]]
  done
  mkdir -p "$bin" "${cfg%/*}"
  mkdir "$cfg"
  install -m 600 config/{config.toml,theme.toml,style.css} session/umbriel.toml "$cfg/"
  for name in rustid rustictl rusti-session rusti-session-action; do
    ln -sT "$root/current/$name" "$bin/$name"
  done
)
```

## 3. Select and verify (each leg)

While logged out of all graphical sessions, check the candidate against the
retained hashes. Set `release` as above. With a known, dedicated prefix only:

```bash
# select
(
  set -euo pipefail; umask 077
  root=$HOME/.local/opt/rusti
  [[ ${release:?} =~ ^[a-zA-Z0-9][a-zA-Z0-9._-]*$ && -x ${verify:?} ]]
  [[ ! -L $root && ! -L $root/releases && ! -L $root/releases/$release ]]
  if [[ -L $root/current ]]; then
    [[ $(readlink "$root/current") =~ ^releases/[a-zA-Z0-9][a-zA-Z0-9._-]*$ ]]
  else
    [[ ! -e $root/current ]]
  fi
  names=(rustid rustictl rusti-session rusti-session-action)
  for name in "${names[@]}"; do
    [[ $(readlink "$HOME/.local/bin/$name") == "$root/current/$name" ]]
  done
  (
    cd "$root/releases/$release"
    for name in "${names[@]}" SHA256SUMS; do [[ -f $name && ! -L $name ]]; done
    for name in "${names[@]}"; do [[ -x $name ]]; done
    sha256sum "${names[@]}" | cmp - SHA256SUMS
    ./rustictl --version
  )
  tmp=$(mktemp -d "$root/.switch.XXXXXXXX")
  ln -sT "releases/$release" "$tmp/current"
  mv -Tf "$tmp/current" "$root/current"
  rmdir "$tmp"
  "$verify" --expected-release "$release" --offline
)
```

Only replacing `current` is atomic. If verification fails after the rename,
stay logged out and recover as below. Before login validate the selected
configuration (`umbriel config validate --json -c "${XDG_CONFIG_HOME:-$HOME/.config}/rusti/umbriel.toml"`;
require valid and no diagnostics). Use only the separately approved additional
login described in the session guide. Make sure the **greeter's** trusted PATH
resolves all four commands to `~/.local/bin` first; check with `type -a` inside
the session too. The verifier checks links in that directory, not PATH order.

After each fresh login set `verify` and `release` again. Run
`"$verify" --expected-release "$release"` and `rustictl status`. Require one
user daemon, correct `/proc/PID/exe` path and digest, no `(deleted)` suffix,
healthy doctor JSON and a usable shell. `--pid` checks only one specified PID;
`--socket` selects the doctor endpoint independently (use the same isolated
session; it does not prove socket ownership). `--no-doctor` and `--offline`
are diagnostics, not acceptance. A stale PID means **stop**: retest after a
clean logout/login, never start a second shell. Record the results in §8.

## 4. Update A to B

Save work, log out normally and check that all Rusti writers have stopped.
From the local console verify A offline as in §3. Take a private snapshot:

```bash
# snapshot
(
  set -euo pipefail; umask 077
  root=$HOME/.local/opt/rusti
  [[ $(readlink "$root/current") == releases/build-a ]]
  backup=$(mktemp -d "$root/pre-update.XXXXXXXX")
  printf 'backup=%q\n' "$backup"
  save() {
    local src=$1 key=$2
    [[ ! -L $src ]]
    if [[ -e $src ]]; then
      [[ -d $src ]]
      cp -aT "$src" "$backup/$key"
    else
      touch "$backup/$key.absent"
    fi
  }
  save "${XDG_CONFIG_HOME:-$HOME/.config}/rusti" config
  save "${XDG_STATE_HOME:-$HOME/.local/state}/rusti" state
  readlink "$root/current" > "$backup/complete"
)
```

Keep the printed assignment and an independent private copy of the complete
snapshot. Build B, repeat §1 then §3 with `release=build-b`, **not** §2.
Exercise settings and state with dummy data. Do not discard A or the snapshot.

## 5. Full downgrade B to A

Log out and stop writers as in §4. Save any new work separately. Confirm the
original A hashes and use §3's **select block only** with `release=build-a`.
Set `backup` using the saved assignment. Inspect the snapshot before restoring:

```bash
# restore
(
  set -euo pipefail; umask 077
  root=$HOME/.local/opt/rusti
  [[ $(readlink "$root/current") == releases/build-a ]]
  [[ ${backup:?} == "$root"/pre-update.* && ! -L $backup && -f $backup/complete ]]
  [[ $(<"$backup/complete") == releases/build-a ]]
  restore() {
    local dst=$1 key=$2 tmp
    [[ ! -L $dst && ( ! -e $dst || -d $dst ) && ! -L $backup/$key ]]
    mkdir -p "${dst%/*}"
    tmp=$(mktemp -d "${dst%/*}/.rusti-restore.XXXXXXXX")
    printf 'Recovery directory: %s\n' "$tmp"
    if [[ -d $backup/$key ]]; then
      [[ ! -e $backup/$key.absent ]]
      cp -aT "$backup/$key" "$tmp/new"
    else
      [[ ! -e $backup/$key && -f $backup/$key.absent ]]
    fi
    if [[ -d $dst ]]; then mv -T "$dst" "$tmp/old"; fi
    if [[ -d $tmp/new ]]; then mv -T "$tmp/new" "$dst"; fi
  }
  restore "${XDG_CONFIG_HOME:-$HOME/.config}/rusti" config
  restore "${XDG_STATE_HOME:-$HOME/.local/state}/rusti" state
)
```

This is **not** a transaction across directories. If interrupted, stay logged
out, inspect the printed directories (`old` retains the displaced tree), fix
the cause and repeat from the intact snapshot. Compare both trees with the
snapshot including previously absent directories. Validate and log in as in §3.

- A restart loses in-memory notifications and temporary inhibitors. Logout
  can lose unsaved work. Verify lock, power settings and shortcuts anew.
- Restoring replaces newer settings, generated colors, launcher history, pins,
  favorites and folder choices. New formats may be incompatible with A.
- An older `rustid` still starts with a config it cannot read, but uses the
  defaults for all of it. This may re-enable previews, ignore muted apps and
  replace a custom lock command with `swaylock -f`. Current builds hide previews,
  clock event titles and notification banners on startup load errors. Earlier
  builds may lack that protection. Before sharing your screen, check that
  `last_error` in `rustictl status --json` is `null` and verify your privacy
  settings and lock command. See [Desk backups](desk.md#local-versions).
- The snapshot can expose private paths and commands. Protect it. External
  wallpapers, notes, clipboard databases, custom helpers and system/greeter
  files are **not** backed up. Symlinks are copied as links, not their targets.

### Copies in `/usr/local`

A setup that copies the programs to `/usr/local/bin` has no `current` link to
switch. Before an update, keep `rustid`, `rustictl` and `rusti-session-action`
in `/usr/local/lib/rusti` with the old release as suffix, and save the matching
config. To switch, install each file under a temporary name in `/usr/local/bin`
and rename it over the old one. Then run `rustictl quit`, restore the config of
that release and start the shell with `umbriel msg spawn rustid`. Open windows
stay. Compare the digest of `/proc/PID/exe` with the installed file afterwards.

## 6. Recovery to a working login

Save work if possible. Use normal logout (`Mod+Ctrl+Alt+Escape` and confirm
on the template), then select the unchanged fallback (often **Umbriel** or
**Umbriel (Noctalia)**). If stuck, use a local recovery console, identify only
the failed test login via `loginctl list-sessions` and follow the
[seat recovery procedure](real-seat-validation.md). Forced termination can
destroy unsaved work. Never remove live sockets or bypass startup checks.
If the first install fails, leave it disabled and use the fallback. For a
failed update, perform §5 while logged out, recheck offline, then retry from
the greeter. Confirm the fallback itself still works.

## 7. Same-Workload Memory, CPU, and Battery Comparison Protocol

Compare **Umbriel (Noctalia)**, **Rusti Release A**, and **Rusti Release B**
under identical conditions on the same machine:

- **Fixed environment:** Same monitor layout, display brightness (e.g. 50%),
  Wi-Fi/Bluetooth state, power profile, `RUSTI_RENDERER=cairo` (default, which
  sets `GSK_RENDERER=cairo`), and same set of open foreground apps. Unplug AC
  power for battery measurements and wait 60 s for power draw to settle.
- **Standard workload (20 minutes per configuration):**
  1. **10 min idle:** Desktop settled on Workspace 1, no user input.
  2. **10 min interactive:** Open/close Control Center 5×, open/query/close
     Launcher 5×, switch workspaces 10×, adjust volume/brightness OSD 5×,
     receive/dismiss 5 notifications.
- **Sampling commands (set `pid` to `rustid` or shell daemon PID):**
  - **Memory (RSS / PSS):**
    ```sh
    grep -E '^(Rss|Pss):' "/proc/$pid/smaps_rollup"
    grep -ci 'nvidia' "/proc/$pid/maps" || true
    ```
  - **CPU usage over 60 s (`CLK_TCK = getconf CLK_TCK`, safe even if `comm` contains spaces):**
    ```sh
    ticks() { awk '{ sub(/^.*\) /, ""); print $12 + $13 }' "/proc/$1/stat"; }
    hz=$(getconf CLK_TCK)
    t0=$(ticks "$pid"); sleep 60; t1=$(ticks "$pid")
    awk -v dt="$((t1 - t0))" -v hz="$hz" 'BEGIN { printf "%.4f%% CPU\n", (dt / hz) / 60 * 100 }'
    ```
  - **Battery draw (on battery power only):**
    ```sh
    upower -i /org/freedesktop/UPower/devices/DisplayDevice | grep -E 'state:|percentage:|energy-rate:|time to empty:'
    ```
    If `energy-rate` is `0` or omitted by firmware, record `unavailable` rather
    than `0 W`.

## 8. Verification and Daily-Use Results

Automated headless checks and real-host daily-use results are strictly
separated.

### Section A — Offline regression coverage

Run `/usr/bin/python3 -I scripts/check-install-rollback.py` in a disposable
Linux test environment. The fixtures use copied ELF stand-ins and a stub CLI,
not graphical logins. Python models the file operations rather than executing
these Bash snippets. The fixtures exercise A → B → A, stale and deleted executables,
config/state replacement, manifests, entry points and health failures. Automatic
PID discovery needs an isolated process list for full coverage. These tests
are not measurements or evidence of hardware acceptance.

### Hardware testing

A development build passed an update and rollback on one laptop. These checks covered the active executable and configuration restoration. Validation of a clean installation through first login, a comparable baseline workload and extended daily use is still pending. Record your own results locally using the protocol above.
