#!/usr/bin/env bash
# Launch an isolated nested Umbriel 1.0 session with rustid for interactive development.
# The Wayland display and session bus are private, not the host system bus or sysfs.
# Interactive audio uses the host Pulse server. Power actions affect the real machine.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"

usage() {
    cat <<'EOF'
Usage: scripts/dev-nested.sh [--headless]

Starts an isolated nested Umbriel 1.0 compositor with a private D-Bus session bus,
private XDG_RUNTIME_DIR / XDG_CACHE_HOME / XDG_STATE_HOME / XDG_CONFIG_HOME,
isolated UMBRIEL_SOCKET, and target/{release,debug}/rustid.

Warning: Wi-Fi, Bluetooth, brightness, inhibitors, suspend, reboot and power off
act on the host. Interactive audio uses the host Pulse socket or PULSE_SERVER.
--headless does not forward the host audio connection.

Environment overrides:
  RUSTI_CONFIG_DIR      Config directory watched by rustid (default: <repo>/config)
  RUSTI_RENDERER        GSK renderer passed to rustid (default: cairo)
  UMBRIEL_DEV_CONFIG    Umbriel config file (default: <repo>/config/dev-umbriel.toml)
  WLR_RENDER_DRM_DEVICE Explicit DRM render node for Umbriel (auto-selects non-NVIDIA)
EOF
}

HEADLESS=0
while (($# > 0)); do
    case "$1" in
        --headless)
            HEADLESS=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "error: unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

for cmd in umbriel dbus-run-session python3; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        echo "error: required command not found in PATH: $cmd" >&2
        exit 1
    fi
done

if [[ -x "$REPO_ROOT/target/release/rustid" && -x "$REPO_ROOT/target/release/rustictl" ]]; then
    BIN_DIR="$REPO_ROOT/target/release"
elif [[ -x "$REPO_ROOT/target/debug/rustid" && -x "$REPO_ROOT/target/debug/rustictl" ]]; then
    BIN_DIR="$REPO_ROOT/target/debug"
else
    echo "error: rustid/rustictl binaries not found. Run: cargo build --release --bins" >&2
    exit 1
fi

DEV_UMBRIEL_CONFIG="${UMBRIEL_DEV_CONFIG:-$REPO_ROOT/config/dev-umbriel.toml}"
RUSTI_CONFIG_DIR="${RUSTI_CONFIG_DIR:-$REPO_ROOT/config}"
RUSTI_RENDERER="${RUSTI_RENDERER:-cairo}"

# Validate the isolated Umbriel config offline before starting anything.
umbriel config validate -c "$DEV_UMBRIEL_CONFIG"

# Capture host Wayland socket path BEFORE stripping/isolating runtime env.
HOST_XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
HOST_WAYLAND_DISPLAY="${WAYLAND_DISPLAY:-}"
HOST_DISPLAY="${DISPLAY:-}"
HOST_WAYLAND_SOCKET=""

if [[ "$HEADLESS" -eq 0 ]]; then
    if [[ -n "$HOST_WAYLAND_DISPLAY" ]]; then
        if [[ "$HOST_WAYLAND_DISPLAY" = /* ]]; then
            HOST_WAYLAND_SOCKET="$HOST_WAYLAND_DISPLAY"
        else
            HOST_WAYLAND_SOCKET="$HOST_XDG_RUNTIME_DIR/$HOST_WAYLAND_DISPLAY"
        fi
        if [[ ! -S "$HOST_WAYLAND_SOCKET" ]]; then
            echo "error: host Wayland socket not found: $HOST_WAYLAND_SOCKET" >&2
            exit 1
        fi
    elif [[ -z "$HOST_DISPLAY" ]]; then
        echo "error: neither WAYLAND_DISPLAY nor DISPLAY is set; run from a graphical session or pass --headless" >&2
        exit 1
    fi
fi

# Resolve the interactive Pulse endpoint before switching to a private runtime.
# Do not pass audio overrides through to the compositor or its child applications.
unset UMBRIEL_SOCKET PULSE_RUNTIME_PATH PIPEWIRE_REMOTE PIPEWIRE_RUNTIME_DIR
if (( HEADLESS )); then
    unset PULSE_SERVER
elif [[ -z "${PULSE_SERVER:-}" && -S "$HOST_XDG_RUNTIME_DIR/pulse/native" ]]; then
    export PULSE_SERVER="unix:$HOST_XDG_RUNTIME_DIR/pulse/native"
fi

# Auto-select a non-NVIDIA DRM render node so nested/headless Umbriel does not wake a sleeping dGPU.
select_non_nvidia_render_node() {
    local node name driver_link driver
    for node in /dev/dri/renderD*; do
        [[ -e "$node" ]] || continue
        name="$(basename "$node")"
        driver_link="$(readlink -f "/sys/class/drm/$name/device/driver" 2>/dev/null || true)"
        driver="$(basename "$driver_link")"
        if [[ -n "$driver" && "$driver" != "nvidia" ]]; then
            printf '%s\n' "$node"
            return 0
        fi
    done
    return 1
}

if [[ -z "${WLR_RENDER_DRM_DEVICE:-}" ]]; then
    if NON_NV_NODE="$(select_non_nvidia_render_node)"; then
        export WLR_RENDER_DRM_DEVICE="$NON_NV_NODE"
    fi
fi

path_bytes() {
    local LC_ALL=C
    printf '%s' "${#1}"
}

TMP_BASE="${TMPDIR:-/tmp}"
TMP_BASE="${TMP_BASE%/}"
TMP_BASE="${TMP_BASE:-/tmp}"
if (( $(path_bytes "$TMP_BASE/rusti-dev-nested.XXXXXX/runtime/umbriel-wayland-0.sock") > 104 \
   || $(path_bytes "$TMP_BASE/rusti-dev-nested.XXXXXX/runtime/rusti-control.sock") > 104 )) \
   && [[ "$TMP_BASE" != "/tmp" ]]; then
    echo "[dev-nested] TMPDIR '$TMP_BASE' would exceed 104-byte Unix sun_path limit; falling back to /tmp"
    TMP_BASE="/tmp"
fi

WORK_DIR="$(mktemp -d "$TMP_BASE/rusti-dev-nested.XXXXXX")"
RT_DIR="$WORK_DIR/runtime"
CONTROL_SOCKET="$RT_DIR/rusti-control.sock"
UMBRIEL_SOCK_PROBE="$RT_DIR/umbriel-wayland-0.sock"
if (( $(path_bytes "$UMBRIEL_SOCK_PROBE") > 104 || $(path_bytes "$CONTROL_SOCKET") > 104 )); then
    echo "error: Unix socket path exceeds 104-byte sun_path limit: $UMBRIEL_SOCK_PROBE ($(path_bytes "$UMBRIEL_SOCK_PROBE") bytes), $CONTROL_SOCKET ($(path_bytes "$CONTROL_SOCKET") bytes)" >&2
    rmdir "$WORK_DIR" 2>/dev/null || true
    exit 1
fi
CACHE_DIR="$WORK_DIR/cache"
STATE_DIR="$WORK_DIR/state"
XDG_CFG_DIR="$WORK_DIR/xdg-config"
mkdir -p "$RT_DIR" "$CACHE_DIR" "$STATE_DIR" "$XDG_CFG_DIR"
chmod 700 "$RT_DIR"

cat >"$WORK_DIR/dbus-session.conf" <<EOF
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <keep_umask/>
  <listen>unix:dir=$RT_DIR</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
EOF

cat >"$WORK_DIR/inner.sh" <<'INNER_EOF'
#!/usr/bin/env bash
set -euo pipefail

BIN_DIR="$1"
DEV_UMBRIEL_CONFIG="$2"
RUSTI_CONFIG_DIR="$3"
RUSTI_RENDERER="$4"
RT_DIR="$5"
CACHE_DIR="$6"
STATE_DIR="$7"
XDG_CFG_DIR="$8"
HEADLESS="$9"
HOST_WAYLAND_SOCKET="${10}"
HOST_DISPLAY="${11}"
RUSTID_PULSE_SERVER="${PULSE_SERVER:-}"
unset PULSE_SERVER

LIVE_UMBRIEL_SOCKET="/run/user/$(id -u)/umbriel-wayland-0.sock"
LIVE_UID1000_SOCKET="/run/user/1000/umbriel-wayland-0.sock"

unset UMBRIEL_SOCKET
export XDG_RUNTIME_DIR="$RT_DIR"
export XDG_CACHE_HOME="$CACHE_DIR"
export XDG_STATE_HOME="$STATE_DIR"
export XDG_CONFIG_HOME="$XDG_CFG_DIR"
export PATH="$BIN_DIR:$PATH"
export RUSTI_CONFIG_DIR="$RUSTI_CONFIG_DIR"
export RUSTI_CONTROL_SOCKET="$RT_DIR/rusti-control.sock"
export RUSTI_RENDERER="$RUSTI_RENDERER"
export NO_AT_BRIDGE=1
export GTK_A11Y=none

UMBRIEL_PID=""
RUSTID_PID=""
INNER_CLEANED=0

cleanup_inner() {
    local rc=$?
    if ((INNER_CLEANED == 1)); then
        return
    fi
    INNER_CLEANED=1
    trap - INT TERM HUP EXIT

    if [[ -n "$RUSTID_PID" ]] && kill -0 "$RUSTID_PID" 2>/dev/null; then
        "$BIN_DIR/rustictl" quit >/dev/null 2>&1 || true
        for _ in $(seq 1 20); do
            kill -0 "$RUSTID_PID" 2>/dev/null || break
            sleep 0.1
        done
        if kill -0 "$RUSTID_PID" 2>/dev/null; then
            kill -TERM "$RUSTID_PID" 2>/dev/null || true
            sleep 0.2
        fi
        if kill -0 "$RUSTID_PID" 2>/dev/null; then
            kill -KILL "$RUSTID_PID" 2>/dev/null || true
        fi
        wait "$RUSTID_PID" 2>/dev/null || true
    fi
    if [[ -n "$UMBRIEL_PID" ]] && kill -0 "$UMBRIEL_PID" 2>/dev/null; then
        kill -TERM "$UMBRIEL_PID" 2>/dev/null || true
        for _ in $(seq 1 20); do
            kill -0 "$UMBRIEL_PID" 2>/dev/null || break
            sleep 0.1
        done
        if kill -0 "$UMBRIEL_PID" 2>/dev/null; then
            kill -KILL "$UMBRIEL_PID" 2>/dev/null || true
        fi
        wait "$UMBRIEL_PID" 2>/dev/null || true
    fi
    exit "$rc"
}
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
trap cleanup_inner EXIT

if [[ "$HEADLESS" -eq 1 ]]; then
    env -u UMBRIEL_SOCKET -u WAYLAND_DISPLAY -u DISPLAY \
        XDG_RUNTIME_DIR="$RT_DIR" \
        XDG_CACHE_HOME="$CACHE_DIR" \
        XDG_STATE_HOME="$STATE_DIR" \
        XDG_CONFIG_HOME="$XDG_CFG_DIR" \
        WLR_BACKENDS=headless \
        WLR_LIBINPUT_NO_DEVICES=1 \
        umbriel -c "$DEV_UMBRIEL_CONFIG" &
    UMBRIEL_PID=$!
elif [[ -n "$HOST_WAYLAND_SOCKET" ]]; then
    # Connect Umbriel to the host Wayland compositor as a nested client while
    # keeping Umbriel's own listening Wayland + IPC sockets and logs inside $WORK_DIR.
    env -u UMBRIEL_SOCKET -u DISPLAY \
        XDG_RUNTIME_DIR="$RT_DIR" \
        XDG_CACHE_HOME="$CACHE_DIR" \
        XDG_STATE_HOME="$STATE_DIR" \
        XDG_CONFIG_HOME="$XDG_CFG_DIR" \
        WAYLAND_DISPLAY="$HOST_WAYLAND_SOCKET" \
        WLR_BACKENDS=wayland \
        umbriel -c "$DEV_UMBRIEL_CONFIG" &
    UMBRIEL_PID=$!
else
    env -u UMBRIEL_SOCKET -u WAYLAND_DISPLAY \
        XDG_RUNTIME_DIR="$RT_DIR" \
        XDG_CACHE_HOME="$CACHE_DIR" \
        XDG_STATE_HOME="$STATE_DIR" \
        XDG_CONFIG_HOME="$XDG_CFG_DIR" \
        DISPLAY="$HOST_DISPLAY" \
        WLR_BACKENDS=x11 \
        umbriel -c "$DEV_UMBRIEL_CONFIG" &
    UMBRIEL_PID=$!
fi

NESTED_SOCK=""
for _ in $(seq 1 100); do
    if ! kill -0 "$UMBRIEL_PID" 2>/dev/null; then
        echo "error: isolated Umbriel exited before opening its IPC socket" >&2
        wait "$UMBRIEL_PID" || true
        exit 1
    fi
    NESTED_SOCK="$(find "$RT_DIR" -maxdepth 1 -type s -name 'umbriel-*.sock' -print -quit)"
    if [[ -n "$NESTED_SOCK" ]]; then
        break
    fi
    sleep 0.1
done

if [[ -z "$NESTED_SOCK" ]]; then
    echo "error: timed out waiting for isolated Umbriel socket in $RT_DIR" >&2
    exit 1
fi

if [[ "$NESTED_SOCK" == "$LIVE_UMBRIEL_SOCKET" || "$NESTED_SOCK" == "$LIVE_UID1000_SOCKET" || "$NESTED_SOCK" != "$RT_DIR/"* ]]; then
    echo "error: isolation invariant violated: UMBRIEL_SOCKET=$NESTED_SOCK" >&2
    exit 1
fi

NESTED_DISPLAY="$(basename "$NESTED_SOCK" .sock)"
NESTED_DISPLAY="${NESTED_DISPLAY#umbriel-}"

export UMBRIEL_SOCKET="$NESTED_SOCK"
export WAYLAND_DISPLAY="$NESTED_DISPLAY"
unset DISPLAY

echo "[dev-nested] Private Wayland display and session bus ready:"
echo "  WARNING: Wi-Fi, Bluetooth, brightness, Caffeine and Lid-Awake affect the host."
echo "  Suspend, Reboot and Power Off act on the real machine, not just this window."
if [[ -n "$RUSTID_PULSE_SERVER" ]]; then
    echo "  Audio controls affect the host Pulse server (or your PULSE_SERVER override)."
    export PULSE_SERVER="$RUSTID_PULSE_SERVER"
elif (( HEADLESS == 0 )); then
    echo "  Audio unavailable: no host Pulse socket found. Check pipewire-pulse or set PULSE_SERVER."
fi
echo "  XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR"
echo "  XDG_CACHE_HOME=$XDG_CACHE_HOME"
echo "  XDG_STATE_HOME=$XDG_STATE_HOME"
echo "  WAYLAND_DISPLAY=$WAYLAND_DISPLAY"
echo "  UMBRIEL_SOCKET=$UMBRIEL_SOCKET"
echo "  RUSTI_CONTROL_SOCKET=$RUSTI_CONTROL_SOCKET"
echo "  Launcher: Alt+Shift+Space (apps), F (windows), V (clipboard), W (wallpaper)"
echo "  Keybinds (shell):   Alt+Shift+B (bar), Alt+Shift+O (control center), Alt+Shift+I (caffeine), Alt+Shift+L (lid-awake), Alt+Shift+Up/Down/M (volume OSD), Alt+Shift+R (reload)"
echo "  Notifications:      Alt+Shift+D (DND), Alt+Shift+A (invoke latest), Alt+Shift+X (dismiss latest)"
echo "  Keybinds (session): Alt+Shift+Return (foot), Alt+Shift+Q (close window), Alt+Shift+Escape (quit nested session)"

"$BIN_DIR/rustid" &
RUSTID_PID=$!

# Keep running until Umbriel exits (e.g. window closed or Alt+Shift+Escape) or a signal arrives.
wait "$UMBRIEL_PID"
INNER_EOF

INNER_PID=""
OUTER_CLEANED=0

reap_isolated_session() {
    if [[ -n "$INNER_PID" ]] && kill -0 "$INNER_PID" 2>/dev/null; then
        kill -TERM "$INNER_PID" 2>/dev/null || true
    fi

    python3 - "$RT_DIR" "$$" "${INNER_PID:-0}" <<'PY'
import os, signal, sys, time

rt_dir = sys.argv[1]
outer_pid = int(sys.argv[2])
inner_pid = int(sys.argv[3])
self_pid = os.getpid()
needle = f"XDG_RUNTIME_DIR={rt_dir}".encode()

def find_isolated_pids() -> list[int]:
    pids = []
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        pid = int(entry)
        if pid in (outer_pid, self_pid):
            continue
        try:
            with open(f"/proc/{pid}/environ", "rb") as f:
                env_bytes = f.read()
        except OSError:
            continue
        if needle in env_bytes.split(b"\0"):
            pids.append(pid)
    return pids

def send_sig(pids: list[int], sig: int) -> None:
    for pid in pids:
        try:
            os.kill(pid, sig)
        except OSError:
            pass

targets = set(find_isolated_pids())
if inner_pid > 0:
    targets.add(inner_pid)
send_sig(sorted(targets), signal.SIGTERM)

deadline = time.monotonic() + 3.0
while time.monotonic() < deadline:
    remaining = find_isolated_pids()
    if not remaining:
        break
    time.sleep(0.1)

remaining = find_isolated_pids()
if remaining:
    send_sig(remaining, signal.SIGKILL)
    kill_deadline = time.monotonic() + 2.0
    while time.monotonic() < kill_deadline:
        if not find_isolated_pids():
            break
        time.sleep(0.1)
PY

    if [[ -n "$INNER_PID" ]]; then
        wait "$INNER_PID" 2>/dev/null || true
        INNER_PID=""
    fi
}

cleanup_outer() {
    local rc=$?
    if ((OUTER_CLEANED == 1)); then
        return
    fi
    OUTER_CLEANED=1
    trap - INT TERM HUP EXIT
    reap_isolated_session || true
    rm -rf "$WORK_DIR"
    exit "$rc"
}
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
trap cleanup_outer EXIT

echo "[dev-nested] Binary dir:     $BIN_DIR"
echo "[dev-nested] Umbriel config: $DEV_UMBRIEL_CONFIG"
echo "[dev-nested] rusti config:   $RUSTI_CONFIG_DIR"
echo "[dev-nested] Renderer:       $RUSTI_RENDERER"
echo "[dev-nested] Runtime dir:    $RT_DIR"
if [[ -n "${WLR_RENDER_DRM_DEVICE:-}" ]]; then
    echo "[dev-nested] DRM render:     $WLR_RENDER_DRM_DEVICE"
fi

# Start an isolated private D-Bus session bus with private XDG_* dirs in background
# so SIGTERM/SIGINT/SIGHUP to the outer script interrupts `wait` and cleanly reaps everything.
env -u UMBRIEL_SOCKET \
    XDG_RUNTIME_DIR="$RT_DIR" \
    XDG_CACHE_HOME="$CACHE_DIR" \
    XDG_STATE_HOME="$STATE_DIR" \
    XDG_CONFIG_HOME="$XDG_CFG_DIR" \
    NO_AT_BRIDGE=1 \
    GTK_A11Y=none \
    dbus-run-session --config-file="$WORK_DIR/dbus-session.conf" -- \
    bash -euo pipefail "$WORK_DIR/inner.sh" \
    "$BIN_DIR" "$DEV_UMBRIEL_CONFIG" "$RUSTI_CONFIG_DIR" "$RUSTI_RENDERER" \
    "$RT_DIR" "$CACHE_DIR" "$STATE_DIR" "$XDG_CFG_DIR" \
    "$HEADLESS" "$HOST_WAYLAND_SOCKET" "$HOST_DISPLAY" &
INNER_PID=$!

set +e
wait "$INNER_PID"
INNER_RC=$?
set -e
INNER_PID=""
exit "$INNER_RC"
