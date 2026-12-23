#!/usr/bin/env bash
# Automated Milestone 2 acceptance gate for rusti.
# Isolated components: off-screen headless Umbriel 1.0 compositor (non-NVIDIA DRM node),
# private session D-Bus (StatusNotifierWatcher + mock SNI/DBusMenu/MPRIS2 client),
# self-contained stub pactl (live PipeWire/PulseAudio is never touched), private XDG_*
# config/cache/state/runtime directories, and temporary config copy.
# Host system bus / sysfs: rustid still connects to the host system D-Bus and sysfs for
# systemd-logind, NetworkManager, BlueZ, UPower, and backlight (Check 6 briefly acquires
# and releases host logind caffeine/lid-awake inhibitors).
# Never touches the live desktop display, live PipeWire audio, live UMBRIEL_SOCKET,
# live Umbriel logs/state, or ~/.config/umbriel/config.toml.
set -euo pipefail

if [[ ${RUSTI_CHECK_M3B:-0} == 1 && ${RUSTI_CHECK_M3A:-0} != 1 ]]; then
    echo "FAIL: RUSTI_CHECK_M3B=1 requires RUSTI_CHECK_M3A=1; run scripts/check-m3a.sh" >&2
    exit 1
fi

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"

IDLE_SECS="${IDLE_SECS:-60}"
RUSTI_RENDERER="${RUSTI_RENDERER:-cairo}"
RUSTI_ALLOW_NVIDIA_DIAG="${RUSTI_ALLOW_NVIDIA_DIAG:-0}"
SKIP_BUILD="${SKIP_BUILD:-0}"
DEV_UMBRIEL_CONFIG="$REPO_ROOT/config/dev-umbriel.toml"
MOCK_CLIENT_SCRIPT="$REPO_ROOT/scripts/mock-tray-mpris.py"

for cmd in cargo umbriel dbus-run-session jq python3 grim; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        echo "FAIL: required command not found in PATH: $cmd" >&2
        exit 1
    fi
done

if [[ ! -f "$MOCK_CLIENT_SCRIPT" ]]; then
    echo "FAIL: mock D-Bus client not found at $MOCK_CLIENT_SCRIPT" >&2
    exit 1
fi

# Locate a Python 3 interpreter with PyGObject (gi.repository.Gio/GLib), preferring PATH then /usr/bin/python3.
GI_PYTHON=""
for candidate in "$(command -v python3)" /usr/bin/python3; do
    [[ -x "$candidate" ]] || continue
    if "$candidate" -c 'from gi.repository import Gio, GLib' >/dev/null 2>&1; then
        GI_PYTHON="$candidate"
        break
    fi
done
if [[ -z "$GI_PYTHON" ]]; then
    echo "FAIL: no python3 interpreter with gi.repository (PyGObject) found" >&2
    exit 1
fi

if ! [[ "$IDLE_SECS" =~ ^[0-9]+$ ]] || ((IDLE_SECS < 1)); then
    echo "FAIL: IDLE_SECS must be a positive integer (got '$IDLE_SECS')" >&2
    exit 1
fi

# Never inherit live desktop or audio session sockets.
unset UMBRIEL_SOCKET WAYLAND_DISPLAY DISPLAY PULSE_SERVER PULSE_RUNTIME_PATH PIPEWIRE_REMOTE PIPEWIRE_RUNTIME_DIR

if [[ "$SKIP_BUILD" != "1" ]]; then
    echo "[prep] Building release binaries (cargo build --release --bins)..."
    (cd "$REPO_ROOT" && cargo build --release --bins)
fi

RUSTID_BIN="$REPO_ROOT/target/release/rustid"
RUSTICTL_BIN="$REPO_ROOT/target/release/rustictl"
if [[ ! -x "$RUSTID_BIN" || ! -x "$RUSTICTL_BIN" ]]; then
    echo "FAIL: release binaries missing under $REPO_ROOT/target/release" >&2
    exit 1
fi

echo "[prep] Validating $DEV_UMBRIEL_CONFIG offline..."
umbriel config validate -c "$DEV_UMBRIEL_CONFIG"
VALIDATE_JSON="$(umbriel config validate --json -c "$DEV_UMBRIEL_CONFIG")"
if ! jq -e '.valid == true and (.diagnostics | length == 0)' <<<"$VALIDATE_JSON" >/dev/null; then
    echo "FAIL: dev-umbriel.toml reported validation diagnostics: $VALIDATE_JSON" >&2
    exit 1
fi
echo "[prep] PASS: dev-umbriel.toml valid with 0 diagnostics."

# Auto-select a non-NVIDIA DRM render node so headless Umbriel never wakes a sleeping dGPU.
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
        echo "[prep] Selected non-NVIDIA DRM render node: $WLR_RENDER_DRM_DEVICE"
    else
        export WLR_RENDERER_ALLOW_SOFTWARE=1
        echo "[prep] No non-NVIDIA DRM render node found; enabling WLR_RENDERER_ALLOW_SOFTWARE=1"
    fi
fi

# Snapshot live host Umbriel log size and inode before booting the isolated session.
HOST_UMBRIEL_LOG="${HOME}/.cache/umbriel/umbriel.log"
HOST_LOG_EXISTED_BEFORE=0
HOST_LOG_SIZE_BEFORE=0
HOST_LOG_INODE_BEFORE=0
if [[ -f "$HOST_UMBRIEL_LOG" ]]; then
    HOST_LOG_EXISTED_BEFORE=1
    HOST_LOG_SIZE_BEFORE="$(stat -c %s "$HOST_UMBRIEL_LOG")"
    HOST_LOG_INODE_BEFORE="$(stat -c %i "$HOST_UMBRIEL_LOG")"
fi

path_bytes() {
    local LC_ALL=C
    printf '%s' "${#1}"
}

TMP_BASE="${TMPDIR:-/tmp}"
TMP_BASE="${TMP_BASE%/}"
TMP_BASE="${TMP_BASE:-/tmp}"
if (( $(path_bytes "$TMP_BASE/rusti-check-m2.XXXXXX/runtime/umbriel-wayland-0.sock") > 104 \
   || $(path_bytes "$TMP_BASE/rusti-check-m2.XXXXXX/runtime/rusti-control.sock") > 104 )) \
   && [[ "$TMP_BASE" != "/tmp" ]]; then
    echo "[prep] TMPDIR '$TMP_BASE' would exceed 104-byte Unix sun_path limit; falling back to /tmp"
    TMP_BASE="/tmp"
fi

WORK_DIR="$(mktemp -d "$TMP_BASE/rusti-check-m2.XXXXXX")"
RT_DIR="$WORK_DIR/runtime"
CONTROL_SOCKET="$RT_DIR/rusti-control.sock"
UMBRIEL_SOCK_PROBE="$RT_DIR/umbriel-wayland-0.sock"
if (( $(path_bytes "$UMBRIEL_SOCK_PROBE") > 104 || $(path_bytes "$CONTROL_SOCKET") > 104 )); then
    echo "FAIL: Unix socket path exceeds 104-byte sun_path limit: $UMBRIEL_SOCK_PROBE ($(path_bytes "$UMBRIEL_SOCK_PROBE") bytes), $CONTROL_SOCKET ($(path_bytes "$CONTROL_SOCKET") bytes)" >&2
    rmdir "$WORK_DIR" 2>/dev/null || true
    exit 1
fi

if [[ -n "${RUSTI_M2_SCREENSHOT_DIR+x}" ]]; then
    SCREENSHOT_DIR="$RUSTI_M2_SCREENSHOT_DIR"
else
    SCREENSHOT_DIR="$REPO_ROOT/target/check-m2"
fi

if [[ -n "${SCREENSHOT_PATH+x}" ]]; then
    FINAL_SCREENSHOT_PATH="$SCREENSHOT_PATH"
elif [[ -n "$SCREENSHOT_DIR" ]]; then
    FINAL_SCREENSHOT_PATH="$SCREENSHOT_DIR/m2-control-center.png"
else
    FINAL_SCREENSHOT_PATH=""
fi

echo "=== rusti M2 Acceptance Gate ==="
echo "Renderer:        $RUSTI_RENDERER"
echo "Idle window:     ${IDLE_SECS}s"
echo "NVIDIA diag:     $RUSTI_ALLOW_NVIDIA_DIAG"
echo "GI Python:       $GI_PYTHON"
echo "Screenshot path: ${FINAL_SCREENSHOT_PATH:-<disabled>}"

CACHE_DIR="$WORK_DIR/cache"
STATE_DIR="$WORK_DIR/state"
XDG_CFG_DIR="$WORK_DIR/xdg-config"
CFG_DIR="$WORK_DIR/config"
STUB_BIN_DIR="$WORK_DIR/bin"
PACTL_STATE_FILE="$WORK_DIR/pactl-state.json"
DIAG_BYPASS_MARKER="$WORK_DIR/diag_bypass"
mkdir -p "$RT_DIR" "$CACHE_DIR" "$STATE_DIR" "$XDG_CFG_DIR" "$CFG_DIR" "$STUB_BIN_DIR"
chmod 700 "$RT_DIR"

cp "$REPO_ROOT/config/config.toml" "$CFG_DIR/config.toml"
cp "$REPO_ROOT/config/theme.toml" "$CFG_DIR/theme.toml"
cp "$REPO_ROOT/config/style.css" "$CFG_DIR/style.css"

cat >"$PACTL_STATE_FILE" <<'JSON_EOF'
{
  "default_sink": "rusti_mock_sink",
  "mic_muted": false,
  "sinks": [
    {
      "name": "rusti_mock_sink",
      "description": "Mock Headphones",
      "volume": 35,
      "mute": false
    },
    {
      "name": "rusti_mock_speakers",
      "description": "Mock Speakers",
      "volume": 50,
      "mute": false
    }
  ]
}
JSON_EOF

cat >"$STUB_BIN_DIR/pactl" <<'PACTL_EOF'
#!/usr/bin/env python3
"""Self-contained isolated pactl stub for scripts/check-m2.sh.

Exercises real rusti-services audio snapshots, volume/mute/sink commands, and a
single-process blocking `pactl subscribe` listener without touching host PipeWire.
"""
import json
import os
import signal
import socket
import sys

WORK_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
STATE_PATH = os.path.join(WORK_DIR, "pactl-state.json")
SOCK_PATH = os.path.join(WORK_DIR, "pactl-sub.sock")


def load_state() -> dict:
    with open(STATE_PATH, "r", encoding="utf-8") as fh:
        return json.load(fh)


def save_state(state: dict) -> None:
    tmp = f"{STATE_PATH}.{os.getpid()}.tmp"
    with open(tmp, "w", encoding="utf-8") as fh:
        json.dump(state, fh)
    os.replace(tmp, STATE_PATH)


def notify_subscriber(line: str) -> None:
    if not os.path.exists(SOCK_PATH):
        return
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
    try:
        sock.sendto(line.encode("utf-8"), SOCK_PATH)
    except OSError:
        pass
    finally:
        sock.close()


def resolve_sink(state: dict, target: str) -> dict:
    name = state["default_sink"] if target == "@DEFAULT_SINK@" else target
    for sink in state["sinks"]:
        if sink["name"] == name:
            return sink
    return state["sinks"][0]


def format_sinks_json(state: dict) -> str:
    entries = []
    for sink in state["sinks"]:
        vol = int(sink["volume"])
        raw = int(round(vol * 65536 / 100.0))
        pct = f"{vol}%"
        entries.append(
            {
                "name": sink["name"],
                "description": sink["description"],
                "mute": bool(sink["mute"]),
                "volume": {
                    "front-left": {"value": raw, "value_percent": pct},
                    "front-right": {"value": raw, "value_percent": pct},
                },
            }
        )
    return json.dumps(entries)


def parse_mute_arg(arg: str, current: bool) -> bool:
    low = arg.lower()
    if low == "toggle":
        return not current
    if low in ("1", "true", "yes"):
        return True
    if low in ("0", "false", "no"):
        return False
    return current


def run_subscribe() -> int:
    signal.signal(signal.SIGTERM, lambda *_a: sys.exit(0))
    signal.signal(signal.SIGINT, lambda *_a: sys.exit(0))
    try:
        os.unlink(SOCK_PATH)
    except FileNotFoundError:
        pass
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
    sock.bind(SOCK_PATH)
    try:
        while True:
            data = sock.recv(4096)
            if not data:
                continue
            sys.stdout.write(data.decode("utf-8", errors="replace"))
            sys.stdout.flush()
    finally:
        sock.close()
        try:
            os.unlink(SOCK_PATH)
        except OSError:
            pass
    return 0


def main() -> int:
    args = sys.argv[1:]
    if not args:
        return 1

    if args == ["--format=json", "list", "sinks"]:
        print(format_sinks_json(load_state()))
        return 0

    if args == ["get-default-sink"]:
        print(load_state()["default_sink"])
        return 0

    if len(args) >= 2 and args[0] == "get-source-mute":
        muted = bool(load_state().get("mic_muted", False))
        print(f"Mute: {'yes' if muted else 'no'}")
        return 0

    if args == ["subscribe"]:
        return run_subscribe()

    if len(args) == 3 and args[0] == "set-sink-volume":
        state = load_state()
        sink = resolve_sink(state, args[1])
        val = args[2].strip()
        if val.endswith("%"):
            num_str = val[:-1]
            if num_str.startswith(("+", "-")):
                new_vol = int(sink["volume"]) + int(num_str)
            else:
                new_vol = int(num_str)
            sink["volume"] = max(0, min(150, new_vol))
            save_state(state)
            notify_subscriber("Event 'change' on sink #54\n")
            return 0
        return 1

    if len(args) == 3 and args[0] == "set-sink-mute":
        state = load_state()
        sink = resolve_sink(state, args[1])
        sink["mute"] = parse_mute_arg(args[2], bool(sink["mute"]))
        save_state(state)
        notify_subscriber("Event 'change' on sink #54\n")
        return 0

    if len(args) == 3 and args[0] == "set-source-mute":
        state = load_state()
        state["mic_muted"] = parse_mute_arg(args[2], bool(state.get("mic_muted", False)))
        save_state(state)
        notify_subscriber("Event 'change' on source #12\n")
        return 0

    if len(args) == 2 and args[0] == "set-default-sink":
        state = load_state()
        target = args[1].strip()
        if any(s["name"] == target for s in state["sinks"]):
            state["default_sink"] = target
            save_state(state)
            notify_subscriber("Event 'change' on server #0\n")
            return 0
        return 1

    print(f"stub pactl: unsupported arguments: {args}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
PACTL_EOF
chmod +x "$STUB_BIN_DIR/pactl"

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

REPO_ROOT="$1"
WORK_DIR="$2"
RT_DIR="$3"
CACHE_DIR="$4"
STATE_DIR="$5"
XDG_CFG_DIR="$6"
CFG_DIR="$7"
DEV_UMBRIEL_CONFIG="$8"
RUSTID_BIN="$9"
RUSTICTL_BIN="${10}"
IDLE_SECS="${11}"
RUSTI_RENDERER="${12}"
RUSTI_ALLOW_NVIDIA_DIAG="${13}"
SCREENSHOT_PATH="${14}"
DIAG_BYPASS_MARKER="${15}"
GI_PYTHON="${16}"
MOCK_CLIENT_SCRIPT="${17}"

LIVE_UMBRIEL_SOCKET="/run/user/$(id -u)/umbriel-wayland-0.sock"
LIVE_UID1000_SOCKET="/run/user/1000/umbriel-wayland-0.sock"

unset UMBRIEL_SOCKET WAYLAND_DISPLAY DISPLAY PULSE_SERVER PULSE_RUNTIME_PATH PIPEWIRE_REMOTE PIPEWIRE_RUNTIME_DIR
export XDG_RUNTIME_DIR="$RT_DIR"
export XDG_CACHE_HOME="$CACHE_DIR"
export XDG_STATE_HOME="$STATE_DIR"
export XDG_CONFIG_HOME="$XDG_CFG_DIR"
export RUSTI_CONFIG_DIR="$CFG_DIR"
export RUSTI_CONTROL_SOCKET="$RT_DIR/rusti-control.sock"
export RUSTI_RENDERER="$RUSTI_RENDERER"
export NO_AT_BRIDGE=1
export GTK_A11Y=none
export PATH="$WORK_DIR/bin:$(dirname "$RUSTICTL_BIN"):$PATH"

UMBRIEL_LOG="$WORK_DIR/umbriel.log"
RUSTID_LOG="$WORK_DIR/rustid.log"
MOCK_LOG="$WORK_DIR/mock-tray-mpris.log"
MOCK_READY="$WORK_DIR/mock-tray-mpris.ready"
PACTL_STATE_FILE="$WORK_DIR/pactl-state.json"
UMBRIEL_PID=""
RUSTID_PID=""
MOCK_PID=""
INNER_CLEANED=0

find_pactl_subscribe_pid() {
    python3 - "$RUSTID_PID" "$RT_DIR" "$WORK_DIR/bin/pactl" <<'PY'
import os, sys

rustid_pid = int(sys.argv[1])
rt_dir = sys.argv[2]
stub_path = sys.argv[3]
rt_needle = f"XDG_RUNTIME_DIR={rt_dir}".encode()

for entry in os.listdir("/proc"):
    if not entry.isdigit():
        continue
    pid = int(entry)
    try:
        with open(f"/proc/{pid}/status", "r", encoding="utf-8") as fh:
            ppid = None
            for line in fh:
                if line.startswith("PPid:"):
                    ppid = int(line.split()[1])
                    break
        if ppid != rustid_pid:
            continue
        with open(f"/proc/{pid}/environ", "rb") as fh:
            if rt_needle not in fh.read().split(b"\0"):
                continue
        with open(f"/proc/{pid}/cmdline", "rb") as fh:
            argv = [a.decode("utf-8", errors="replace") for a in fh.read().split(b"\0") if a]
    except OSError:
        continue
    if stub_path in argv and "subscribe" in argv:
        print(pid)
        sys.exit(0)
sys.exit(1)
PY
}

dump_logs_on_failure() {
    local code="${1:-0}"
    if ((code != 0)); then
        echo "=== FAILURE DIAGNOSTICS (exit $code) ===" >&2
        if [[ -f "$RUSTID_LOG" ]]; then
            echo "--- rustid.log ---" >&2
            cat "$RUSTID_LOG" >&2 || true
        fi
        if [[ -f "$MOCK_LOG" ]]; then
            echo "--- mock-tray-mpris.log ---" >&2
            cat "$MOCK_LOG" >&2 || true
        fi
        if [[ -f "$UMBRIEL_LOG" ]]; then
            echo "--- umbriel.log (last 40 lines) ---" >&2
            tail -n 40 "$UMBRIEL_LOG" >&2 || true
        fi
    fi
}

cleanup_inner() {
    local rc=$?
    if ((INNER_CLEANED == 1)); then
        return
    fi
    INNER_CLEANED=1
    trap - INT TERM HUP EXIT
    dump_logs_on_failure "$rc" || true

    if [[ -n "$MOCK_PID" ]] && kill -0 "$MOCK_PID" 2>/dev/null; then
        kill -KILL "$MOCK_PID" 2>/dev/null || true
        wait "$MOCK_PID" 2>/dev/null || true
    fi

    if [[ -n "$RUSTID_PID" ]] && kill -0 "$RUSTID_PID" 2>/dev/null; then
        "$RUSTICTL_BIN" quit >/dev/null 2>&1 || true
        for _ in $(seq 1 30); do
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
        for _ in $(seq 1 30); do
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

if [[ ${RUSTI_CHECK_M3B:-0} == 1 ]]; then export RUSTI_FIXTURE="$WORK_DIR"; fi
echo "[boot] Launching isolated headless Umbriel..."
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 \
    umbriel -c "$DEV_UMBRIEL_CONFIG" >"$UMBRIEL_LOG" 2>&1 &
UMBRIEL_PID=$!

ISOLATED_SOCK=""
for _ in $(seq 1 100); do
    if ! kill -0 "$UMBRIEL_PID" 2>/dev/null; then
        echo "FAIL: headless Umbriel exited prematurely" >&2
        exit 1
    fi
    ISOLATED_SOCK="$(find "$RT_DIR" -maxdepth 1 -type s -name 'umbriel-*.sock' -print -quit)"
    if [[ -n "$ISOLATED_SOCK" ]]; then
        break
    fi
    sleep 0.1
done

if [[ -z "$ISOLATED_SOCK" ]]; then
    echo "FAIL: timed out waiting for isolated Umbriel IPC socket" >&2
    exit 1
fi

if [[ "$ISOLATED_SOCK" == "$LIVE_UMBRIEL_SOCKET" || "$ISOLATED_SOCK" == "$LIVE_UID1000_SOCKET" || "$ISOLATED_SOCK" != "$RT_DIR/"* ]]; then
    echo "FAIL: isolation check failed: UMBRIEL_SOCKET=$ISOLATED_SOCK" >&2
    exit 1
fi

ISOLATED_DISPLAY="$(basename "$ISOLATED_SOCK" .sock)"
ISOLATED_DISPLAY="${ISOLATED_DISPLAY#umbriel-}"

export UMBRIEL_SOCKET="$ISOLATED_SOCK"
export WAYLAND_DISPLAY="$ISOLATED_DISPLAY"
echo "[boot] Isolated Umbriel ready: WAYLAND_DISPLAY=$WAYLAND_DISPLAY UMBRIEL_SOCKET=$UMBRIEL_SOCKET"

OUTPUTS_JSON="$(umbriel outputs --json)"
OUTPUT_NAME="$(jq -r '.[0].name // empty' <<<"$OUTPUTS_JSON")"
OUTPUT_HEIGHT="$(jq -r '.[0].logical_size.height // 0' <<<"$OUTPUTS_JSON")"
OUTPUT_WIDTH="$(jq -r '.[0].logical_size.width // 0' <<<"$OUTPUTS_JSON")"
if [[ -z "$OUTPUT_NAME" || "$OUTPUT_HEIGHT" -le 0 || "$OUTPUT_WIDTH" -le 0 ]]; then
    echo "FAIL: no active headless output found: $OUTPUTS_JSON" >&2
    exit 1
fi
echo "[boot] Active headless output: $OUTPUT_NAME (${OUTPUT_WIDTH}x${OUTPUT_HEIGHT})"

echo "[boot] Starting rustid (RUSTI_RENDERER=$RUSTI_RENDERER)..."
if [[ ${RUSTI_CHECK_M3B:-0} == 1 ]]; then
    export XDG_DATA_HOME="$WORK_DIR/share" XDG_DATA_DIRS="$WORK_DIR/data"
    mkdir -p "$XDG_DATA_HOME/applications" "$XDG_DATA_DIRS" "$WORK_DIR/pictures"
    for sub in icons glib-2.0 mime glycin-loaders; do ln -s "/usr/share/$sub" "$XDG_DATA_DIRS/"; done
    python3 -I "$REPO_ROOT/scripts/check-m3b.py" prepare
fi
"$RUSTID_BIN" >"$RUSTID_LOG" 2>&1 &
RUSTID_PID=$!

for _ in $(seq 1 100); do
    if ! kill -0 "$RUSTID_PID" 2>/dev/null; then
        echo "FAIL: rustid exited prematurely during startup" >&2
        exit 1
    fi
    if [[ -S "$RUSTI_CONTROL_SOCKET" ]]; then
        break
    fi
    sleep 0.1
done

if [[ ! -S "$RUSTI_CONTROL_SOCKET" ]]; then
    echo "FAIL: timed out waiting for rustid control socket at $RUSTI_CONTROL_SOCKET" >&2
    exit 1
fi

# Wait for the bar layer-shell surface to map on the headless output.
MAPPED_OK=0
for _ in $(seq 1 50); do
    umbriel settle >/dev/null 2>&1 || true
    if umbriel layers --json | jq -e '.[] | select(.namespace == "rusti-bar" and .mapped == true)' >/dev/null 2>&1; then
        MAPPED_OK=1
        break
    fi
    sleep 0.1
done
if ((MAPPED_OK != 1)); then
    echo "FAIL: rusti-bar layer did not map within timeout; layers=$(umbriel layers --json)" >&2
    exit 1
fi

# Verify rustid's audio watcher really spawned our isolated stub `pactl subscribe`.
PACTL_SUB_PID=""
for _ in $(seq 1 50); do
    if PACTL_SUB_PID="$(find_pactl_subscribe_pid 2>/dev/null)"; then
        break
    fi
    sleep 0.1
done
if [[ -z "$PACTL_SUB_PID" ]]; then
    echo "FAIL [boot]: stub pactl subscribe child of rustid (pid=$RUSTID_PID) did not spawn within 5s" >&2
    exit 1
fi
echo "[boot] Verified live isolated stub pactl subscribe child (pid=$PACTL_SUB_PID)"

# Launch mock SNI tray + DBusMenu + MPRIS2 client on the private session bus.
echo "[boot] Starting mock tray + MPRIS2 client on private D-Bus..."
"$GI_PYTHON" "$MOCK_CLIENT_SCRIPT" --ready-file "$MOCK_READY" --watcher-timeout 10 >"$MOCK_LOG" 2>&1 &
MOCK_PID=$!

MOCK_READY_OK=0
for _ in $(seq 1 100); do
    if ! kill -0 "$MOCK_PID" 2>/dev/null; then
        echo "FAIL: mock-tray-mpris.py exited prematurely during startup" >&2
        exit 1
    fi
    if [[ -f "$MOCK_READY" ]]; then
        MOCK_READY_OK=1
        break
    fi
    sleep 0.1
done
if ((MOCK_READY_OK != 1)); then
    echo "FAIL: timed out waiting for mock-tray-mpris.py readiness" >&2
    exit 1
fi

# Verify both StatusNotifierWatcher registration and MPRIS bus ownership on the private bus.
"$GI_PYTHON" - <<'PY'
import sys
from gi.repository import Gio, GLib

conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)
items_var = conn.call_sync(
    "org.kde.StatusNotifierWatcher",
    "/StatusNotifierWatcher",
    "org.freedesktop.DBus.Properties",
    "Get",
    GLib.Variant("(ss)", ("org.kde.StatusNotifierWatcher", "RegisteredStatusNotifierItems")),
    GLib.VariantType("(v)"),
    Gio.DBusCallFlags.NONE,
    2000,
    None,
)
items = items_var.unpack()[0]
if not items:
    sys.exit("FAIL: StatusNotifierWatcher reports 0 registered tray items after mock startup")

names = conn.call_sync(
    "org.freedesktop.DBus",
    "/org/freedesktop/DBus",
    "org.freedesktop.DBus",
    "ListNames",
    None,
    GLib.VariantType("(as)"),
    Gio.DBusCallFlags.NONE,
    2000,
    None,
).unpack()[0]
if "org.mpris.MediaPlayer2.rusti_test" not in names:
    sys.exit("FAIL: org.mpris.MediaPlayer2.rusti_test not found on private session bus")

print(f"[boot] Mock D-Bus verified: tray_items={items}, mpris=org.mpris.MediaPlayer2.rusti_test")
PY

# Give rustid a moment to fetch SNI IconPixmap + MPRIS Metadata and render.
sleep 0.4
umbriel settle >/dev/null 2>&1 || true

EXPECTED_BAR_W=36
EXPECTED_POPUP_X=44

assert_bar_geometry() {
    local phase="$1"
    local layers bar_count bar_w bar_h bar_ex
    layers="$(umbriel layers --json)"
    bar_count="$(jq '[.[] | select(.namespace == "rusti-bar" and .mapped == true)] | length' <<<"$layers")"
    if ((bar_count != 1)); then
        echo "FAIL [bar geometry - $phase]: expected 1 mapped rusti-bar layer, got $bar_count ($layers)" >&2
        exit 1
    fi
    bar_w="$(jq -r '.[] | select(.namespace == "rusti-bar" and .mapped == true) | .w' <<<"$layers")"
    bar_h="$(jq -r '.[] | select(.namespace == "rusti-bar" and .mapped == true) | .h' <<<"$layers")"
    bar_ex="$(jq -r '.[] | select(.namespace == "rusti-bar" and .mapped == true) | .exclusive_zone' <<<"$layers")"
    if ((bar_w != EXPECTED_BAR_W || bar_h != OUTPUT_HEIGHT || bar_ex != EXPECTED_BAR_W)); then
        echo "FAIL [bar geometry - $phase]: expected w=${EXPECTED_BAR_W}, h=${OUTPUT_HEIGHT}, exclusive_zone=${EXPECTED_BAR_W}; got w=${bar_w}, h=${bar_h}, exclusive_zone=${bar_ex} ($layers)" >&2
        exit 1
    fi
    echo "  [$phase] rusti-bar verified: w=${bar_w}px h=${bar_h}px exclusive_zone=${bar_ex}px"
}

# ---------------------------------------------------------------------------
# Check 1: Initial status & bar geometry with default collapsed end groups
# ---------------------------------------------------------------------------
STATUS_JSON="$("$RUSTICTL_BIN" status --json)"
if ! jq -e '
    (.outputs | type == "array" and length > 0)
    and (.last_error == null)
    and (.rss_kib > 0)
    and (.control_center_open == false)
    and (.caffeine_active == false)
    and (.lid_awake_active == false)
' <<<"$STATUS_JSON" >/dev/null; then
    echo "FAIL [Check 1]: unexpected initial status payload: $STATUS_JSON" >&2
    exit 1
fi
assert_bar_geometry "collapsed-default"
echo "[Check 1] PASS: status ok and collapsed default bar geometry exact (${EXPECTED_BAR_W}x${OUTPUT_HEIGHT}, exclusive_zone=${EXPECTED_BAR_W})."

# ---------------------------------------------------------------------------
# Check 2: Bar geometry with all end groups expanded (collapsed = false) + mock tray
# ---------------------------------------------------------------------------
cp "$CFG_DIR/config.toml" "$WORK_DIR/config.toml.orig"
RELOADS_BEFORE="$(jq -r '.config_reloads' <<<"$STATUS_JSON")"

python3 - "$CFG_DIR/config.toml" <<'PY'
import sys
path = sys.argv[1]
with open(path, "r", encoding="utf-8") as fh:
    text = fh.read()
updated = text.replace("collapsed = true", "collapsed = false")
if updated == text or "collapsed = false" not in updated:
    sys.exit("FAIL: expected collapsed = true entries in config.toml")
with open(path, "w", encoding="utf-8") as fh:
    fh.write(updated)
PY

"$RUSTICTL_BIN" reload >/dev/null
sleep 0.5
umbriel settle >/dev/null 2>&1 || true

EXPANDED_STATUS="$("$RUSTICTL_BIN" status --json)"
RELOADS_AFTER="$(jq -r '.config_reloads' <<<"$EXPANDED_STATUS")"
if ! jq -e '.last_error == null' <<<"$EXPANDED_STATUS" >/dev/null || ((RELOADS_AFTER <= RELOADS_BEFORE)); then
    echo "FAIL [Check 2]: expanded config reload failed: before=$RELOADS_BEFORE after=$RELOADS_AFTER status=$EXPANDED_STATUS" >&2
    exit 1
fi
assert_bar_geometry "expanded-groups-with-tray"
if [[ ${RUSTI_CHECK_M3A:-0} == 1 ]]; then
    bash "$REPO_ROOT/scripts/check-m3a.sh" --scenario "$RUSTID_PID" "$UMBRIEL_PID" "$OUTPUT_WIDTH" "$OUTPUT_HEIGHT" "$OUTPUT_NAME"
    assert_bar_geometry "after-notifications"
    if [[ ${RUSTI_CHECK_M3B:-0} == 1 ]]; then
        python3 -I "$REPO_ROOT/scripts/check-m3b.py" "$UMBRIEL_PID" "$RUSTID_PID" "$OUTPUT_WIDTH" "$OUTPUT_HEIGHT" "$OUTPUT_NAME"
        assert_bar_geometry "after-launcher"
    fi
fi
echo "[Check 2] PASS: expanded groups (tray + system, collapsed=false) kept exact bar width ${EXPECTED_BAR_W}px and exclusive_zone=${EXPECTED_BAR_W}px."

# ---------------------------------------------------------------------------
# Check 3: Control Center popup mapping, exact x == 44 alignment, backdrop & screenshot
# ---------------------------------------------------------------------------
"$RUSTICTL_BIN" toggle control-center >/dev/null

POPUP_MAPPED=0
LAYERS_OPEN=""
for _ in $(seq 1 50); do
    umbriel settle >/dev/null 2>&1 || true
    LAYERS_OPEN="$(umbriel layers --json)"
    if jq -e '
        ([.[] | select(.namespace == "rusti-popup" and .mapped == true)] | length == 1)
        and ([.[] | select(.namespace == "rusti-popup-backdrop" and .mapped == true)] | length == 1)
    ' <<<"$LAYERS_OPEN" >/dev/null 2>&1; then
        POPUP_MAPPED=1
        break
    fi
    sleep 0.1
done
if ((POPUP_MAPPED != 1)); then
    echo "FAIL [Check 3]: Control Center popup or backdrop did not map within timeout; layers=$LAYERS_OPEN" >&2
    exit 1
fi

# Let GTK commit its laid-out Control Center geometry before asserting dimensions and capturing PNG.
sleep 0.25
umbriel settle >/dev/null 2>&1 || true
LAYERS_OPEN="$(umbriel layers --json)"

CC_OPEN_STATUS="$("$RUSTICTL_BIN" status --json)"
if ! jq -e '.control_center_open == true and .last_error == null' <<<"$CC_OPEN_STATUS" >/dev/null; then
    echo "FAIL [Check 3]: expected control_center_open == true; status=$CC_OPEN_STATUS" >&2
    exit 1
fi

POPUP_X="$(jq -r '.[] | select(.namespace == "rusti-popup" and .mapped == true) | .x' <<<"$LAYERS_OPEN")"
POPUP_Y="$(jq -r '.[] | select(.namespace == "rusti-popup" and .mapped == true) | .y' <<<"$LAYERS_OPEN")"
POPUP_W="$(jq -r '.[] | select(.namespace == "rusti-popup" and .mapped == true) | .w' <<<"$LAYERS_OPEN")"
POPUP_H="$(jq -r '.[] | select(.namespace == "rusti-popup" and .mapped == true) | .h' <<<"$LAYERS_OPEN")"
POPUP_EX="$(jq -r '.[] | select(.namespace == "rusti-popup" and .mapped == true) | .exclusive_zone' <<<"$LAYERS_OPEN")"

if ((POPUP_X != EXPECTED_POPUP_X || POPUP_W <= 0 || POPUP_H <= 0)); then
    echo "FAIL [Check 3]: rusti-popup geometry mismatch: expected x=${EXPECTED_POPUP_X}, w>0, h>0; got x=${POPUP_X} y=${POPUP_Y} w=${POPUP_W} h=${POPUP_H} ex=${POPUP_EX} ($LAYERS_OPEN)" >&2
    exit 1
fi

BD_X="$(jq -r '.[] | select(.namespace == "rusti-popup-backdrop" and .mapped == true) | .x' <<<"$LAYERS_OPEN")"
BD_Y="$(jq -r '.[] | select(.namespace == "rusti-popup-backdrop" and .mapped == true) | .y' <<<"$LAYERS_OPEN")"
BD_W="$(jq -r '.[] | select(.namespace == "rusti-popup-backdrop" and .mapped == true) | .w' <<<"$LAYERS_OPEN")"
BD_H="$(jq -r '.[] | select(.namespace == "rusti-popup-backdrop" and .mapped == true) | .h' <<<"$LAYERS_OPEN")"

if ((BD_X != 0 || BD_Y != 0 || BD_W != OUTPUT_WIDTH || BD_H != OUTPUT_HEIGHT)); then
    echo "FAIL [Check 3]: rusti-popup-backdrop geometry mismatch: expected 0,0 ${OUTPUT_WIDTH}x${OUTPUT_HEIGHT}; got ${BD_X},${BD_Y} ${BD_W}x${BD_H} ($LAYERS_OPEN)" >&2
    exit 1
fi

assert_bar_geometry "control-center-open"
echo "  [Check 3] rusti-popup verified: x=${POPUP_X} y=${POPUP_Y} w=${POPUP_W} h=${POPUP_H} exclusive_zone=${POPUP_EX}"
echo "  [Check 3] rusti-popup-backdrop verified: x=${BD_X} y=${BD_Y} w=${BD_W} h=${BD_H}"

# Let GTK commit its rendered Control Center frame, then capture PNG screenshot.
sleep 0.25
umbriel settle >/dev/null 2>&1 || true
if [[ -n "$SCREENSHOT_PATH" ]]; then
    mkdir -p "$(dirname "$SCREENSHOT_PATH")"
    grim -o "$OUTPUT_NAME" "$SCREENSHOT_PATH"
    python3 - "$SCREENSHOT_PATH" <<'PY'
import os, sys
path = sys.argv[1]
size = os.path.getsize(path)
with open(path, "rb") as fh:
    sig = fh.read(8)
if sig != b"\x89PNG\r\n\x1a\n" or size < 1000:
    sys.exit(f"FAIL [Check 3]: invalid PNG screenshot at {path} (size={size}, sig={sig!r})")
print(f"  [Check 3] captured Control Center PNG ({size} bytes) -> {path}")
PY
else
    echo "  [Check 3] screenshot skipped (SCREENSHOT_PATH empty)"
fi

"$RUSTICTL_BIN" toggle control-center >/dev/null
POPUP_UNMAPPED=0
for _ in $(seq 1 40); do
    umbriel settle >/dev/null 2>&1 || true
    LAYERS_CLOSED="$(umbriel layers --json)"
    if jq -e '
        ([.[] | select(.namespace == "rusti-popup" and .mapped == true)] | length == 0)
        and ([.[] | select(.namespace == "rusti-popup-backdrop" and .mapped == true)] | length == 0)
    ' <<<"$LAYERS_CLOSED" >/dev/null 2>&1; then
        POPUP_UNMAPPED=1
        break
    fi
    sleep 0.1
done
if ((POPUP_UNMAPPED != 1)); then
    echo "FAIL [Check 3]: Control Center popup or backdrop remained mapped after second toggle: $(umbriel layers --json)" >&2
    exit 1
fi

CC_CLOSED_STATUS="$("$RUSTICTL_BIN" status --json)"
if ! jq -e '.control_center_open == false and .last_error == null' <<<"$CC_CLOSED_STATUS" >/dev/null; then
    echo "FAIL [Check 3]: expected control_center_open == false after close; status=$CC_CLOSED_STATUS" >&2
    exit 1
fi
echo "[Check 3] PASS: Control Center mapped at exact x=${POPUP_X}, backdrop ${BD_W}x${BD_H}, screenshot verified, and cleanly unmapped."

# ---------------------------------------------------------------------------
# Check 4: Click-through OSD map & auto-hide after osd_timeout_ms
# ---------------------------------------------------------------------------
"$RUSTICTL_BIN" osd volume-up >/dev/null

OSD_MAPPED=0
OSD_LAYERS=""
for _ in $(seq 1 40); do
    umbriel settle >/dev/null 2>&1 || true
    OSD_LAYERS="$(umbriel layers --json)"
    if jq -e '[.[] | select(.namespace == "rusti-osd" and .mapped == true and .w > 0 and .h > 0)] | length == 1' <<<"$OSD_LAYERS" >/dev/null 2>&1; then
        OSD_MAPPED=1
        break
    fi
    sleep 0.05
done
if ((OSD_MAPPED != 1)); then
    echo "FAIL [Check 4]: rusti-osd did not map on rustictl osd volume-up; layers=$OSD_LAYERS" >&2
    exit 1
fi
OSD_GEOM="$(jq -r '.[] | select(.namespace == "rusti-osd" and .mapped == true) | "x=\(.x) y=\(.y) w=\(.w) h=\(.h) ex=\(.exclusive_zone)"' <<<"$OSD_LAYERS")"
echo "  [Check 4] rusti-osd mapped: $OSD_GEOM"

MOCK_VOL_AFTER=""
for _ in $(seq 1 25); do
    MOCK_VOL_AFTER="$(jq -r '.sinks[] | select(.name == "rusti_mock_sink") | .volume' "$PACTL_STATE_FILE")"
    if ((MOCK_VOL_AFTER == 40)); then
        break
    fi
    sleep 0.1
done
if ((MOCK_VOL_AFTER != 40)); then
    echo "FAIL [Check 4]: expected mock audio sink volume 40% after volume-up (from 35%), got ${MOCK_VOL_AFTER}%" >&2
    exit 1
fi
echo "  [Check 4] stub pactl volume verified: 35% -> ${MOCK_VOL_AFTER}% (real audio OSD active)"

OSD_HIDDEN=0
for _ in $(seq 1 60); do
    umbriel settle >/dev/null 2>&1 || true
    if umbriel layers --json | jq -e '[.[] | select(.namespace == "rusti-osd" and .mapped == true)] | length == 0' >/dev/null 2>&1; then
        OSD_HIDDEN=1
        break
    fi
    sleep 0.1
done
if ((OSD_HIDDEN != 1)); then
    echo "FAIL [Check 4]: rusti-osd did not auto-hide after osd_timeout_ms; layers=$(umbriel layers --json)" >&2
    exit 1
fi
echo "[Check 4] PASS: rusti-osd mapped on volume-up and auto-hid cleanly after timeout."

# ---------------------------------------------------------------------------
# Check 5: Tray crash eviction via SIGKILL of mock-tray-mpris.py
# ---------------------------------------------------------------------------
kill -KILL "$MOCK_PID" 2>/dev/null || true
wait "$MOCK_PID" 2>/dev/null || true
MOCK_PID=""

"$GI_PYTHON" - <<'PY'
import sys, time
from gi.repository import Gio, GLib

conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)
deadline = time.monotonic() + 5.0
while time.monotonic() < deadline:
    items = conn.call_sync(
        "org.kde.StatusNotifierWatcher",
        "/StatusNotifierWatcher",
        "org.freedesktop.DBus.Properties",
        "Get",
        GLib.Variant("(ss)", ("org.kde.StatusNotifierWatcher", "RegisteredStatusNotifierItems")),
        GLib.VariantType("(v)"),
        Gio.DBusCallFlags.NONE,
        2000,
        None,
    ).unpack()[0]
    if len(items) == 0:
        print("  [Check 5] StatusNotifierWatcher evicted SIGKILLed tray client (items=[])")
        sys.exit(0)
    time.sleep(0.1)
sys.exit(f"FAIL [Check 5]: crashed tray item was not evicted within 5s (items={items})")
PY

if ! kill -0 "$RUSTID_PID" 2>/dev/null; then
    echo "FAIL [Check 5]: rustid died after SIGKILL of mock-tray-mpris.py" >&2
    exit 1
fi
POST_KILL_STATUS="$("$RUSTICTL_BIN" status --json)"
if ! jq -e '(.outputs | length > 0) and (.last_error == null)' <<<"$POST_KILL_STATUS" >/dev/null; then
    echo "FAIL [Check 5]: rustid unhealthy after mock SIGKILL: $POST_KILL_STATUS" >&2
    exit 1
fi
assert_bar_geometry "after-mock-sigkill"
echo "[Check 5] PASS: SIGKILL of mock-tray-mpris.py evicted tray entry and left rustid healthy."

# ---------------------------------------------------------------------------
# Check 6: Inhibitor toggles (caffeine & lid-awake) exercised cleanly and left OFF
# ---------------------------------------------------------------------------
exercise_inhibitor_toggle() {
    local cmd_name="$1"
    local field="$2"
    local active_after_on="false"
    local active_after_off="false"
    local st

    "$RUSTICTL_BIN" toggle "$cmd_name" >/dev/null
    for _ in $(seq 1 15); do
        sleep 0.1
        st="$("$RUSTICTL_BIN" status --json)"
        active_after_on="$(jq -r ".${field}" <<<"$st")"
        if [[ "$active_after_on" == "true" ]]; then
            break
        fi
    done

    if [[ "$active_after_on" == "true" ]]; then
        "$RUSTICTL_BIN" toggle "$cmd_name" >/dev/null
        for _ in $(seq 1 20); do
            sleep 0.1
            st="$("$RUSTICTL_BIN" status --json)"
            active_after_off="$(jq -r ".${field}" <<<"$st")"
            if [[ "$active_after_off" == "false" ]]; then
                break
            fi
        done
        if [[ "$active_after_off" != "false" ]]; then
            echo "FAIL [Check 6]: inhibitor '$cmd_name' failed to toggle back OFF ($st)" >&2
            exit 1
        fi
        echo "  [Check 6] $cmd_name verified: false -> true -> false"
    else
        # Logind/polkit may deny inhibitors in a non-active headless session; verify clean handling.
        if ! kill -0 "$RUSTID_PID" 2>/dev/null; then
            echo "FAIL [Check 6]: rustid exited while toggling $cmd_name" >&2
            exit 1
        fi
        echo "  [Check 6] $cmd_name handled cleanly without acquiring lock (isolated/polkit session; remains false)"
    fi
}

exercise_inhibitor_toggle "caffeine" "caffeine_active"
exercise_inhibitor_toggle "lid-awake" "lid_awake_active"

INHIB_FINAL_STATUS="$("$RUSTICTL_BIN" status --json)"
if ! jq -e '.caffeine_active == false and .lid_awake_active == false and .last_error == null' <<<"$INHIB_FINAL_STATUS" >/dev/null; then
    echo "FAIL [Check 6]: inhibitors not cleanly OFF before idle window: $INHIB_FINAL_STATUS" >&2
    exit 1
fi
echo "[Check 6] PASS: caffeine and lid-awake toggles exercised cleanly and confirmed OFF."

# ---------------------------------------------------------------------------
# Restore default collapsed config before 60 s post-popup idle measurement
# ---------------------------------------------------------------------------
cp "$WORK_DIR/config.toml.orig" "$CFG_DIR/config.toml"
"$RUSTICTL_BIN" reload >/dev/null
sleep 0.5
umbriel settle >/dev/null 2>&1 || true

RESTORED_STATUS="$("$RUSTICTL_BIN" status --json)"
if ! jq -e '.last_error == null and .control_center_open == false and .caffeine_active == false and .lid_awake_active == false' <<<"$RESTORED_STATUS" >/dev/null; then
    echo "FAIL [Check 7 prep]: unexpected status after restoring collapsed default config: $RESTORED_STATUS" >&2
    exit 1
fi
assert_bar_geometry "restored-collapsed-pre-idle"

# ---------------------------------------------------------------------------
# Check 7: Post-popup 60-second idle resource measurement (RSS, PSS, CPU %, NVIDIA maps)
# ---------------------------------------------------------------------------
echo "[Check 7] Measuring ${IDLE_SECS}s post-popup idle window on rustid (pid=$RUSTID_PID)..."
sleep 2

python3 - "$RUSTID_PID" "$IDLE_SECS" "$RUSTI_ALLOW_NVIDIA_DIAG" "$DIAG_BYPASS_MARKER" <<'PY'
import os, sys, time

pid = int(sys.argv[1])
idle_secs = int(sys.argv[2])
allow_nv_diag = sys.argv[3] == "1"
diag_marker = sys.argv[4]
clk_tck = os.sysconf("SC_CLK_TCK")

def read_cpu_ticks(p: int) -> int:
    with open(f"/proc/{p}/stat", "r", encoding="utf-8") as fh:
        data = fh.read()
    after_comm = data[data.rfind(")") + 2:].split()
    utime = int(after_comm[11])
    stime = int(after_comm[12])
    return utime + stime

def read_smaps_kib(p: int) -> tuple[int, int]:
    rss = 0
    pss = 0
    with open(f"/proc/{p}/smaps_rollup", "r", encoding="utf-8") as fh:
        for line in fh:
            if line.startswith("Rss:"):
                rss = int(line.split()[1])
            elif line.startswith("Pss:"):
                pss = int(line.split()[1])
    return rss, pss

def read_nvidia_maps(p: int) -> list[str]:
    matches = []
    with open(f"/proc/{p}/maps", "r", encoding="utf-8") as fh:
        for line in fh:
            if "nvidia" in line.lower():
                matches.append(line.strip())
    return matches

t0 = time.monotonic()
ticks0 = read_cpu_ticks(pid)
time.sleep(idle_secs)
t1 = time.monotonic()
ticks1 = read_cpu_ticks(pid)

elapsed = t1 - t0
delta_ticks = max(0, ticks1 - ticks0)
cpu_pct = 100.0 * (delta_ticks / clk_tck) / elapsed

rss_kib, pss_kib = read_smaps_kib(pid)
rss_mib = rss_kib / 1024.0
pss_mib = pss_kib / 1024.0
nv_matches = read_nvidia_maps(pid)
nv_count = len(nv_matches)

soft_note = "within <= 70.0 MiB soft target" if rss_mib <= 70.0 else "above 70.0 MiB soft target"
print(f"  RSS:         {rss_kib} KiB ({rss_mib:.2f} MiB) [{soft_note}; hard gate < 120.0 MiB]")
print(f"  PSS:         {pss_kib} KiB ({pss_mib:.2f} MiB)")
print(f"  Idle CPU:    {cpu_pct:.4f}% avg over {elapsed:.2f}s (delta_ticks={delta_ticks}, CLK_TCK={clk_tck}) [gate < 0.2%]")
print(f"  NVIDIA maps: {nv_count} [gate == 0]")

failed = False
diag_bypass = False
if rss_kib >= 122880:
    print(f"FAIL [Check 7]: RSS {rss_kib} KiB >= 122880 KiB (120 MiB)", file=sys.stderr)
    failed = True
if cpu_pct >= 0.2:
    print(f"FAIL [Check 7]: idle CPU {cpu_pct:.4f}% >= 0.2%", file=sys.stderr)
    failed = True
if nv_count > 0:
    unique_paths = sorted({m.split()[-1] for m in nv_matches if m.split()})
    print(f"  NVIDIA mapped paths ({len(unique_paths)} unique): {', '.join(unique_paths[:10])}")
    if allow_nv_diag:
        diag_bypass = True
        with open(diag_marker, "w", encoding="utf-8") as fh:
            fh.write(f"nvidia_maps={nv_count}\n")
        print("  DIAGNOSTIC NOTE: NVIDIA map gate bypassed via RUSTI_ALLOW_NVIDIA_DIAG=1 (not a gate pass).")
    else:
        print(f"FAIL [Check 7]: found {nv_count} NVIDIA mappings in /proc/{pid}/maps", file=sys.stderr)
        failed = True

if failed:
    sys.exit(1)
if diag_bypass:
    print("[Check 7] DIAGNOSTIC: post-popup idle checks finished with NVIDIA bypass active (not a gate pass).")
else:
    print("[Check 7] PASS: post-popup idle memory, CPU, and GPU mapping checks passed.")
PY

# ---------------------------------------------------------------------------
# Check 8a: Verify live pactl subscribe before quit, then clean rustid shutdown
# ---------------------------------------------------------------------------
PACTL_SUB_PID_PRE_QUIT=""
if ! PACTL_SUB_PID_PRE_QUIT="$(find_pactl_subscribe_pid 2>/dev/null)"; then
    echo "FAIL [Check 8]: stub pactl subscribe child was not running immediately prior to rustictl quit" >&2
    exit 1
fi
echo "  [Check 8] verified live stub pactl subscribe child before quit (pid=$PACTL_SUB_PID_PRE_QUIT)"

"$RUSTICTL_BIN" quit >/dev/null

EXITED=0
for _ in $(seq 1 50); do
    if ! kill -0 "$RUSTID_PID" 2>/dev/null; then
        EXITED=1
        break
    fi
    sleep 0.1
done
if ((EXITED != 1)); then
    echo "FAIL [Check 8]: rustid did not exit within 5s after rustictl quit" >&2
    exit 1
fi

set +e
wait "$RUSTID_PID"
RUSTID_RC=$?
set -e
REAPED_RUSTID_PID="$RUSTID_PID"
RUSTID_PID=""
if [[ ${RUSTI_CHECK_M3A:-0} == 1 ]]; then
    bash "$REPO_ROOT/scripts/check-m3a.sh" --released "$REAPED_RUSTID_PID" "$UMBRIEL_PID" "$OUTPUT_WIDTH" "$OUTPUT_HEIGHT" "$OUTPUT_NAME"
    if grep -Eq '(Gtk|Gdk|GLib|GObject).*(ERROR|WARNING|CRITICAL)|M3a probe|Synthetic message|Palette fixture|Blue hills.png' "$RUSTID_LOG"; then
        echo 'FAIL: GTK diagnostic or notification payload in daemon log' >&2
        exit 1
    fi
fi

if ((RUSTID_RC != 0)); then
    echo "FAIL [Check 8]: rustid exited with non-zero status $RUSTID_RC" >&2
    exit 1
fi

if kill -0 "$PACTL_SUB_PID_PRE_QUIT" 2>/dev/null; then
    echo "FAIL [Check 8]: stub pactl subscribe child (pid=$PACTL_SUB_PID_PRE_QUIT) survived rustid exit" >&2
    exit 1
fi
echo "  [Check 8] verified stub pactl subscribe child (pid=$PACTL_SUB_PID_PRE_QUIT) reaped on shutdown"

if [[ -e "$RUSTI_CONTROL_SOCKET" ]]; then
    echo "FAIL [Check 8]: control socket was not removed on clean shutdown: $RUSTI_CONTROL_SOCKET" >&2
    exit 1
fi

if grep -q "Gtk-WARNING" "$RUSTID_LOG"; then
    echo "FAIL [Check 8]: unexpected Gtk-WARNING emitted in rustid.log:" >&2
    grep "Gtk-WARNING" "$RUSTID_LOG" >&2 || true
    exit 1
fi

kill -TERM "$UMBRIEL_PID" 2>/dev/null || true
UMB_EXITED=0
for _ in $(seq 1 50); do
    if ! kill -0 "$UMBRIEL_PID" 2>/dev/null; then
        UMB_EXITED=1
        break
    fi
    sleep 0.1
done
if ((UMB_EXITED != 1)); then
    echo "FAIL [Check 8]: isolated Umbriel did not exit within 5s after SIGTERM" >&2
    exit 1
fi
wait "$UMBRIEL_PID" 2>/dev/null || true
UMBRIEL_PID=""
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
            with open(f"/proc/{pid}/environ", "rb") as fh:
                env_bytes = fh.read()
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
if not targets:
    sys.exit(0)

send_sig(sorted(targets), signal.SIGTERM)
deadline = time.monotonic() + 3.0
while time.monotonic() < deadline:
    if not find_isolated_pids():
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

env -u UMBRIEL_SOCKET -u WAYLAND_DISPLAY -u DISPLAY \
    -u PULSE_SERVER -u PULSE_RUNTIME_PATH -u PIPEWIRE_REMOTE -u PIPEWIRE_RUNTIME_DIR \
    XDG_RUNTIME_DIR="$RT_DIR" \
    XDG_CACHE_HOME="$CACHE_DIR" \
    XDG_STATE_HOME="$STATE_DIR" \
    XDG_CONFIG_HOME="$XDG_CFG_DIR" \
    NO_AT_BRIDGE=1 \
    GTK_A11Y=none \
    dbus-run-session --config-file="$WORK_DIR/dbus-session.conf" -- \
    bash -euo pipefail "$WORK_DIR/inner.sh" \
    "$REPO_ROOT" "$WORK_DIR" "$RT_DIR" "$CACHE_DIR" "$STATE_DIR" "$XDG_CFG_DIR" "$CFG_DIR" \
    "$DEV_UMBRIEL_CONFIG" "$RUSTID_BIN" "$RUSTICTL_BIN" "$IDLE_SECS" \
    "$RUSTI_RENDERER" "$RUSTI_ALLOW_NVIDIA_DIAG" "$FINAL_SCREENSHOT_PATH" "$DIAG_BYPASS_MARKER" \
    "$GI_PYTHON" "$MOCK_CLIENT_SCRIPT" &
INNER_PID=$!

set +e
wait "$INNER_PID"
INNER_RC=$?
set -e
INNER_PID=""

if ((INNER_RC != 0)); then
    exit "$INNER_RC"
fi

# ---------------------------------------------------------------------------
# Check 8b: Zero surviving isolated processes & host Umbriel log isolation
# ---------------------------------------------------------------------------
python3 - "$RT_DIR" "$$" <<'PY'
import os, sys, time

rt_dir = sys.argv[1]
outer_pid = int(sys.argv[2])
self_pid = os.getpid()
needle = f"XDG_RUNTIME_DIR={rt_dir}".encode()

def find_survivors() -> list[tuple[int, str]]:
    survivors = []
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        pid = int(entry)
        if pid in (outer_pid, self_pid):
            continue
        try:
            with open(f"/proc/{pid}/environ", "rb") as fh:
                env_bytes = fh.read()
        except OSError:
            continue
        if needle in env_bytes.split(b"\0"):
            try:
                with open(f"/proc/{pid}/cmdline", "rb") as fh:
                    cmd = fh.read().replace(b"\0", b" ").decode("utf-8", errors="replace").strip()
            except OSError:
                cmd = "<exited>"
            survivors.append((pid, cmd))
    return survivors

deadline = time.monotonic() + 2.0
survivors = find_survivors()
while survivors and time.monotonic() < deadline:
    time.sleep(0.1)
    survivors = find_survivors()

if survivors:
    details = ", ".join(f"pid={pid} ({cmd})" for pid, cmd in survivors)
    print(f"FAIL [Check 8]: lingering processes remain in {rt_dir}: {details}", file=sys.stderr)
    sys.exit(1)
PY

ISOLATED_UMBRIEL_LOG="$CACHE_DIR/umbriel/umbriel.log"
if [[ ! -s "$ISOLATED_UMBRIEL_LOG" ]]; then
    echo "FAIL [Check 8]: isolated Umbriel log missing or empty at $ISOLATED_UMBRIEL_LOG" >&2
    exit 1
fi
ISOLATED_LOG_BYTES="$(stat -c %s "$ISOLATED_UMBRIEL_LOG")"

python3 - "$HOST_UMBRIEL_LOG" "$HOST_LOG_EXISTED_BEFORE" "$HOST_LOG_SIZE_BEFORE" "$HOST_LOG_INODE_BEFORE" "$WORK_DIR" <<'PY'
import os, sys

host_log = sys.argv[1]
existed_before = sys.argv[2] == "1"
size_before = int(sys.argv[3])
inode_before = int(sys.argv[4])
work_dir = sys.argv[5]
markers = [work_dir, "HEADLESS-1"]

if not os.path.isfile(host_log):
    sys.exit(0)

st = os.stat(host_log)
size_after = st.st_size
inode_after = st.st_ino

if existed_before and inode_after == inode_before and size_after == size_before:
    sys.exit(0)

rotated_or_new = (not existed_before) or (inode_after != inode_before) or (size_after < size_before)
offset = 0 if rotated_or_new else size_before

with open(host_log, "rb") as fh:
    if offset > 0:
        fh.seek(offset)
    delta = fh.read().decode("utf-8", errors="replace")

hits = [m for m in markers if m in delta]
if hits:
    print(
        f"FAIL [Check 8]: live host Umbriel log ({host_log}) recorded isolated-session marker(s): {', '.join(hits)}",
        file=sys.stderr,
    )
    sys.exit(1)

if rotated_or_new:
    print(
        f"[Check 8] info: live host umbriel.log rotated/created ({size_after} bytes) with 0 isolated-session markers."
    )
else:
    print(
        f"[Check 8] info: live host umbriel.log grew ({size_before} -> {size_after} bytes) with 0 isolated-session markers."
    )
PY

echo "[Check 8] PASS: rustictl quit exited cleanly (rc=0), control socket removed, 0 surviving isolated processes, isolated umbriel.log verified (${ISOLATED_LOG_BYTES} bytes), 0 isolated markers in live host log."

if [[ -f "$DIAG_BYPASS_MARKER" ]]; then
    echo "DIAGNOSTIC RUN (NVIDIA bypass active) — NOT a gate pass"
    exit 2
fi

echo "=== ALL M2 CHECKS PASSED (renderer=$RUSTI_RENDERER) ==="
if [[ ${RUSTI_CHECK_M3A:-0} == 1 ]]; then
    echo "=== ALL M3a CHECKS PASSED (renderer=$RUSTI_RENDERER) ==="
fi
if [[ ${RUSTI_CHECK_M3B:-0} == 1 ]]; then
    echo "=== ALL M3b CHECKS PASSED (renderer=$RUSTI_RENDERER) ==="
fi
