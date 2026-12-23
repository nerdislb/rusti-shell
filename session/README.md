# Umbriel (rusti) — optional login template

These files do not register a login. Keep **Umbriel (Noctalia)** as the working
session. Never run `rusti-session`, its actions or this compositor configuration
from another desktop, a nested compositor or SSH. Do not include it in the
normal Umbriel configuration.

## Offline check

From the repository root, run `python3 scripts/check-m4-session.py` with
Python 3.11+, Bash, jq, coreutils, `flock`, `busctl`, `dbus-daemon` and Umbriel
1.1. Login tests use a private, activation-free D-Bus in a temporary 0700
runtime directory. They inherit no display, IPC or bus addresses and point
the system bus at a nonexistent private path. The check runs
`umbriel config validate --json -c` on a private copy,
checks the desktop entry (also with `desktop-file-validate` when available),
checks shell syntax and tests login and actions against stand-ins. It never
runs a real compositor, locker, desktop helper or Rust daemon. This does not
prove that session startup, PAM, inhibitors or physical shortcuts work.

## On site only, after separate approval

1. Confirm the greeter still offers **Umbriel (Noctalia)** and that you have
   a local recovery console. Leave the existing entry, default login, PAM,
   autostarts and `~/.config/umbriel/` unchanged. Do not enable autologin.
2. The greeter login needs a local `XDG_SEAT`, positive `XDG_VTNR`,
   a private `XDG_RUNTIME_DIR` and a user-owned Unix socket at
   `$XDG_RUNTIME_DIR/bus`. Neither the directory nor the socket may be a
   symlink. Leave `DBUS_SESSION_BUS_ADDRESS` unset or set it to exactly
   `unix:path=$XDG_RUNTIME_DIR/bus` with the path expanded. Alternative
   transports, address lists and extra parameters are rejected. The launcher
   requires a bounded `GetId` reply from that bus without service activation.
   Use a trusted `PATH` with the executable `rusti-session` and `rusti-session-action`
   scripts, `umbriel`, `rustid`, `rustictl`, `jq`, `timeout`, `mktemp`, `rm`,
   `busctl`, `flock`, `python3` (Linux, standard library),
   `swayidle` (logind support), `swaylock` (working PAM), `awww-daemon`, `awww`,
   `polkit-gnome-authentication-agent-1`, `wl-paste`, `wl-copy`, `cliphist`,
   `grim`, `slurp`, `foot`, `nano`, `gio`, `glycin-thumbnailer` and `pactl`.
   If the polkit agent is installed in a private library directory, expose
   that executable on the **session's** PATH first. No dependencies are fetched.
3. Review and stage this `umbriel.toml` beside `config.toml`, `theme.toml` and
   `style.css` from `config/` in `$XDG_CONFIG_HOME/rusti` (default
   `~/.config/rusti`). Keep `services.lock_command = "swaylock -f"`. Under
   `[launcher]`, set `wallpaper_dir` to an absolute directory of local images
   and `wallpaper_command = ["awww", "img"]`. The palette expects a command
   that returns promptly, not a long-running wallpaper process. Without this
   edit the wallpaper picker is unconfigured. `umbriel-colors.toml` is optional.
4. Review clipboard retention first: both text and images, including screenshots,
   can persist in the user's `cliphist` database across logouts. Do not use
   sensitive material for acceptance. If this is unsuitable, leave the session
   disabled. The template does not sandbox user files or services.
5. Only then make `umbriel-rusti.desktop` available as an **additional** Wayland
   session in the greeter's session directory. Log out normally, then select
   **Umbriel (rusti)**. The launcher checks for graphical session markers,
   prerequisites and a clean validation report before running `umbriel -c` with
   the absolute rusti config path. It does not use `start-umbriel`, start a
   bus, import an activation environment or change system services.

The launcher locks the user-owned 0700 runtime directory against concurrent
Rusti logins. It waits for Umbriel and forwards TERM, INT and HUP. On logout,
clients can lose Wayland before they unlink their sockets. For the default
`wayland-0` session only, the launcher waits up to one second for the two
known endpoints (`rusti-wayland-0.sock`, `wayland-0-awww-daemon.sock`) to
retire. It checks `/proc/net/unix`, connection refusal, ownership and inode
identity before unlinking. This assumes a trusted same-user session, not
hostile concurrent changes to the runtime directory. Other display names,
forced termination of the launcher or surviving clients can leave markers.
The next login still refuses any existing marker; it never cleans up on entry.

**Fallback:** If login fails, select **Umbriel (Noctalia)** at the greeter.
If the shell fails after login, use **Mod+Ctrl+Alt+Escape** and confirm logout
in Umbriel. If even that fails, use the local recovery console to end only the
failed test login, then select Noctalia. Do not work around the startup guards
or start another compositor alongside it. Stale runtime markers can also
block login; investigate locally before retrying. For versioned binary
staging, updates, running-executable verification, and full rollback steps, see
[docs/install-update-rollback.md](../docs/install-update-rollback.md).

## Local acceptance and limits

- Try **Mod+Return** (terminal), **Mod+Q** (close), **Mod+arrows**, **Mod+1–0** (workspaces 1–10),
  **Mod+L** (layout), **Mod+O** (overview),
  **Mod+Shift+Space** (bar) and **Mod+Shift+Ctrl+Space** (edit rusti in nano).
  Try **Mod+Space** / **Alt+Space**, **Alt+Tab**, **Mod+Ctrl+V**, **Mod+Ctrl+W** /
  **Mod+Ctrl+Space** for apps, windows, clipboard and wallpaper respectively.
  **Print** or **Mod+Ctrl+Alt+C** selects a region; **Shift+Print** copies the desktop.
  Both work without `rustid`, but only the running shell shows the result card.
  **Mod+Print** records a region and **Mod+Shift+Print** the focused display
  (optional, needs `gpu-screen-recorder`); press either key again to stop.
  This template uses the German keyboard layout. **Mod+Escape** and the power
  key open the Control Center; neither shortcut directly powers off the machine.
- Check **Mod+Ctrl+O** (Control Center), **Mod+Ctrl+Alt+comma** (DND),
  **Mod+comma** / **Mod+Shift+comma** (invoke / dismiss latest), volume,
  microphone and brightness keys, the polkit prompt and multiple outputs.
- Verify **Mod+Ctrl+L** and local PAM unlock **before** testing power transitions.
  `swayidle -w` requests `swaylock -f` on lock and before sleep regardless of
  Caffeine. Only the ten-minute idle timeout consults `caffeine_active`
  (**Mod+Ctrl+I**); a failed or malformed status still requests a lock. A
  skipped timeout is not polled again until the next idle cycle.
- Check `rustictl status --json` after **Mod+Ctrl+Shift+L**. Only confirmed
  `lid_awake_active` turns off `eDP-1` on close. Open requests panel power on
  even if the inhibitor was released; it never unlocks. Both hooks hold the
  same runtime lock through the status check and the panel command. They wait
  up to five seconds for the lock; status and DPMS each get one second plus
  one second to stop. A blocked or failed hook can miss a transition; the
  hooks do not poll hardware or retry. Logind decides normal lid policy.
  Confirm the connector, docked behavior, quick close/open,
  lock before sleep and resume on the actual laptop.
- Preflight checks availability, not service health. Autostarts are not
  supervised. A missing delay inhibitor, a failed locker or logind's delay
  limit can leave a session unsecured. Do not rely on it until the local
  tests pass. Verify the greeter fallback again after logout.
- Follow [docs/real-seat-validation.md](../docs/real-seat-validation.md) to
  record actual physical-seat hardware results separately from offline fixtures
  and to track mandatory lid/suspend rechecks after relevant changes.
