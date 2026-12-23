#!/usr/bin/env bash
# Automated Milestone 1 acceptance gate for rusti.
# Runs entirely off-screen against an isolated headless Umbriel 1.0 compositor
# with a private D-Bus session bus, private XDG_* directories, and temporary config copy.
# Never touches the live Noctalia session, live UMBRIEL_SOCKET, live Umbriel logs/state,
# or ~/.config/umbriel/config.toml.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"

IDLE_SECS="${IDLE_SECS:-60}"
RUSTI_RENDERER="${RUSTI_RENDERER:-cairo}"
RUSTI_ALLOW_NVIDIA_DIAG="${RUSTI_ALLOW_NVIDIA_DIAG:-0}"
SKIP_BUILD="${SKIP_BUILD:-0}"
SCREENSHOT_PATH="${SCREENSHOT_PATH-$REPO_ROOT/target/check-m1/m1-preview.png}"
DEV_UMBRIEL_CONFIG="$REPO_ROOT/config/dev-umbriel.toml"

for cmd in cargo umbriel dbus-run-session jq python3 grim foot; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        echo "FAIL: required command not found in PATH: $cmd" >&2
        exit 1
    fi
done

if ! [[ "$IDLE_SECS" =~ ^[0-9]+$ ]] || ((IDLE_SECS < 1)); then
    echo "FAIL: IDLE_SECS must be a positive integer (got '$IDLE_SECS')" >&2
    exit 1
fi

# Never inherit the live session's UMBRIEL_SOCKET.
unset UMBRIEL_SOCKET

echo "=== rusti M1 Acceptance Gate ==="
echo "Renderer:        $RUSTI_RENDERER"
echo "Idle window:     ${IDLE_SECS}s"
echo "NVIDIA diag:     $RUSTI_ALLOW_NVIDIA_DIAG"
echo "Screenshot path: ${SCREENSHOT_PATH:-<disabled>}"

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
if (( $(path_bytes "$TMP_BASE/rusti-check-m1.XXXXXX/runtime/umbriel-wayland-0.sock") > 104 \
   || $(path_bytes "$TMP_BASE/rusti-check-m1.XXXXXX/runtime/rusti-control.sock") > 104 )) \
   && [[ "$TMP_BASE" != "/tmp" ]]; then
    echo "[prep] TMPDIR '$TMP_BASE' would exceed 104-byte Unix sun_path limit; falling back to /tmp"
    TMP_BASE="/tmp"
fi

WORK_DIR="$(mktemp -d "$TMP_BASE/rusti-check-m1.XXXXXX")"
RT_DIR="$WORK_DIR/runtime"
CONTROL_SOCKET="$RT_DIR/rusti-control.sock"
UMBRIEL_SOCK_PROBE="$RT_DIR/umbriel-wayland-0.sock"
if (( $(path_bytes "$UMBRIEL_SOCK_PROBE") > 104 || $(path_bytes "$CONTROL_SOCKET") > 104 )); then
    echo "FAIL: Unix socket path exceeds 104-byte sun_path limit: $UMBRIEL_SOCK_PROBE ($(path_bytes "$UMBRIEL_SOCK_PROBE") bytes), $CONTROL_SOCKET ($(path_bytes "$CONTROL_SOCKET") bytes)" >&2
    rmdir "$WORK_DIR" 2>/dev/null || true
    exit 1
fi
CACHE_DIR="$WORK_DIR/cache"
STATE_DIR="$WORK_DIR/state"
XDG_CFG_DIR="$WORK_DIR/xdg-config"
CFG_DIR="$WORK_DIR/config"
DIAG_BYPASS_MARKER="$WORK_DIR/diag_bypass"
mkdir -p "$RT_DIR" "$CACHE_DIR" "$STATE_DIR" "$XDG_CFG_DIR" "$CFG_DIR"
chmod 700 "$RT_DIR"

cp "$REPO_ROOT/config/config.toml" "$CFG_DIR/config.toml"
cp "$REPO_ROOT/config/theme.toml" "$CFG_DIR/theme.toml"
cp "$REPO_ROOT/config/style.css" "$CFG_DIR/style.css"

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

LIVE_UMBRIEL_SOCKET="/run/user/$(id -u)/umbriel-wayland-0.sock"
LIVE_UID1000_SOCKET="/run/user/1000/umbriel-wayland-0.sock"

unset UMBRIEL_SOCKET WAYLAND_DISPLAY DISPLAY
export XDG_RUNTIME_DIR="$RT_DIR"
export XDG_CACHE_HOME="$CACHE_DIR"
export XDG_STATE_HOME="$STATE_DIR"
export XDG_CONFIG_HOME="$XDG_CFG_DIR"
export RUSTI_CONFIG_DIR="$CFG_DIR"
export RUSTI_CONTROL_SOCKET="$RT_DIR/rusti-control.sock"
export RUSTI_RENDERER="$RUSTI_RENDERER"
export NO_AT_BRIDGE=1
export GTK_A11Y=none
export PATH="$(dirname "$RUSTICTL_BIN"):$PATH"

UMBRIEL_LOG="$WORK_DIR/umbriel.log"
RUSTID_LOG="$WORK_DIR/rustid.log"
UMBRIEL_PID=""
RUSTID_PID=""
INNER_CLEANED=0

dump_logs_on_failure() {
    local code="${1:-0}"
    if ((code != 0)); then
        echo "=== FAILURE DIAGNOSTICS (exit $code) ===" >&2
        if [[ -f "$RUSTID_LOG" ]]; then
            echo "--- rustid.log ---" >&2
            cat "$RUSTID_LOG" >&2 || true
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
if [[ -z "$OUTPUT_NAME" || "$OUTPUT_HEIGHT" -le 0 ]]; then
    echo "FAIL: no active headless output found: $OUTPUTS_JSON" >&2
    exit 1
fi
echo "[boot] Active headless output: $OUTPUT_NAME (${OUTPUT_WIDTH}x${OUTPUT_HEIGHT})"

echo "[boot] Starting rustid (RUSTI_RENDERER=$RUSTI_RENDERER)..."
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

# Wait for the layer-shell surface to map on the headless output.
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

# ---------------------------------------------------------------------------
# Check 1: rustictl status --json
# ---------------------------------------------------------------------------
STATUS_JSON="$("$RUSTICTL_BIN" status --json)"
if ! jq -e '(.outputs | type == "array" and length > 0) and (.last_error == null) and (.rss_kib > 0)' <<<"$STATUS_JSON" >/dev/null; then
    echo "FAIL [Check 1]: unexpected status payload: $STATUS_JSON" >&2
    exit 1
fi
echo "[Check 1] PASS: status ok (outputs=$(jq -c '.outputs' <<<"$STATUS_JSON"), last_error=null)"

# ---------------------------------------------------------------------------
# Check 2: Layer geometry (full output height, exact 36 px width, exclusive_zone == width) & toggle bar
# ---------------------------------------------------------------------------
EXPECTED_BAR_W=36
INITIAL_BAR_W=""
INITIAL_BAR_EX=""

assert_bar_mapped_full_height() {
    local phase="$1"
    local layers bar_count bar_w bar_h bar_ex
    layers="$(umbriel layers --json)"
    bar_count="$(jq '[.[] | select(.namespace == "rusti-bar" and .mapped == true)] | length' <<<"$layers")"
    if ((bar_count != 1)); then
        echo "FAIL [Check 2 - $phase]: expected 1 mapped rusti-bar layer, got $bar_count ($layers)" >&2
        exit 1
    fi
    bar_w="$(jq -r '.[] | select(.namespace == "rusti-bar" and .mapped == true) | .w' <<<"$layers")"
    bar_h="$(jq -r '.[] | select(.namespace == "rusti-bar" and .mapped == true) | .h' <<<"$layers")"
    bar_ex="$(jq -r '.[] | select(.namespace == "rusti-bar" and .mapped == true) | .exclusive_zone' <<<"$layers")"
    if ((bar_h != OUTPUT_HEIGHT)); then
        echo "FAIL [Check 2 - $phase]: expected full output height $OUTPUT_HEIGHT, got h=$bar_h ($layers)" >&2
        exit 1
    fi
    if ((bar_w != EXPECTED_BAR_W)); then
        echo "FAIL [Check 2 - $phase]: expected exact bar width ${EXPECTED_BAR_W}px, got w=${bar_w}px ($layers)" >&2
        exit 1
    fi
    if ((bar_ex != bar_w)); then
        echo "FAIL [Check 2 - $phase]: expected exclusive_zone == width (${bar_w}px), got exclusive_zone=${bar_ex}px ($layers)" >&2
        exit 1
    fi
    if [[ -z "$INITIAL_BAR_W" ]]; then
        INITIAL_BAR_W="$bar_w"
        INITIAL_BAR_EX="$bar_ex"
    elif ((bar_w != INITIAL_BAR_W || bar_ex != INITIAL_BAR_EX)); then
        echo "FAIL [Check 2 - $phase]: bar geometry drifted from initial w=${INITIAL_BAR_W}px ex=${INITIAL_BAR_EX}px to w=${bar_w}px ex=${bar_ex}px ($layers)" >&2
        exit 1
    fi
    echo "[Check 2 - $phase] verified rusti-bar mapped: w=${bar_w}px h=${bar_h}px (output ${OUTPUT_HEIGHT}px) exclusive_zone=${bar_ex}px"
}

assert_bar_mapped_full_height "initial"

"$RUSTICTL_BIN" toggle bar >/dev/null
UNMAPPED_OK=0
for _ in $(seq 1 30); do
    umbriel settle >/dev/null 2>&1 || true
    if umbriel layers --json | jq -e '[.[] | select(.namespace == "rusti-bar" and .mapped == true)] | length == 0' >/dev/null 2>&1; then
        UNMAPPED_OK=1
        break
    fi
    sleep 0.1
done
if ((UNMAPPED_OK != 1)); then
    echo "FAIL [Check 2 - hide]: rusti-bar remained mapped after toggle: $(umbriel layers --json)" >&2
    exit 1
fi
echo "[Check 2 - hide] verified rusti-bar unmapped after first toggle"

"$RUSTICTL_BIN" toggle bar >/dev/null
RESTORED_OK=0
for _ in $(seq 1 30); do
    umbriel settle >/dev/null 2>&1 || true
    if umbriel layers --json | jq -e '[.[] | select(.namespace == "rusti-bar" and .mapped == true)] | length == 1' >/dev/null 2>&1; then
        RESTORED_OK=1
        break
    fi
    sleep 0.1
done
if ((RESTORED_OK != 1)); then
    echo "FAIL [Check 2 - restore]: rusti-bar did not re-map after second toggle: $(umbriel layers --json)" >&2
    exit 1
fi
assert_bar_mapped_full_height "restored"
echo "[Check 2] PASS: layer geometry (w=${INITIAL_BAR_W}px, exclusive_zone=${INITIAL_BAR_EX}px) and toggle hide/restore verified."

# ---------------------------------------------------------------------------
# Check 2b: Windowed dock-focus width & exclusive_zone stability
# ---------------------------------------------------------------------------
echo "[Check 2b] Launching pinned dock client (foot) to verify bar width/exclusive_zone stability on focus..."
umbriel msg spawn foot sleep 30 >/dev/null

FOOT_WIN_ID=""
FOOT_PID=""
for _ in $(seq 1 50); do
    umbriel settle >/dev/null 2>&1 || true
    WINDOWS_JSON="$(umbriel windows --json)"
    FOOT_WIN_ID="$(jq -r '.[] | select((.app_id // "" | ascii_downcase) == "foot" and .focused == true) | .id' <<<"$WINDOWS_JSON" | head -n 1)"
    if [[ -n "$FOOT_WIN_ID" ]]; then
        FOOT_PID="$(jq -r --arg id "$FOOT_WIN_ID" '.[] | select(.id == $id) | .pid // 0' <<<"$WINDOWS_JSON" | head -n 1)"
        break
    fi
    sleep 0.1
done
if [[ -z "$FOOT_WIN_ID" ]]; then
    echo "FAIL [Check 2b]: foot window did not open and gain focus within timeout; windows=$(umbriel windows --json)" >&2
    exit 1
fi

# Allow rustid to process the Umbriel windows event and commit its focused dock frame.
sleep 0.3
umbriel settle >/dev/null 2>&1 || true
assert_bar_mapped_full_height "dock-focused"

# Close foot cleanly before subsequent checks and the idle measurement window.
umbriel msg window-close "$FOOT_WIN_ID" >/dev/null 2>&1 || true
FOOT_CLOSED=0
for _ in $(seq 1 30); do
    umbriel settle >/dev/null 2>&1 || true
    if umbriel windows --json | jq -e 'length == 0' >/dev/null 2>&1; then
        FOOT_CLOSED=1
        break
    fi
    sleep 0.1
done
if ((FOOT_CLOSED != 1)); then
    umbriel msg window-kill "$FOOT_WIN_ID" >/dev/null 2>&1 || true
    for _ in $(seq 1 20); do
        umbriel settle >/dev/null 2>&1 || true
        if umbriel windows --json | jq -e 'length == 0' >/dev/null 2>&1; then
            FOOT_CLOSED=1
            break
        fi
        sleep 0.1
    done
fi
if ((FOOT_CLOSED != 1)); then
    echo "FAIL [Check 2b]: foot window did not close cleanly; windows=$(umbriel windows --json)" >&2
    exit 1
fi
if [[ -n "$FOOT_PID" && "$FOOT_PID" =~ ^[0-9]+$ && "$FOOT_PID" -gt 0 ]]; then
    for _ in $(seq 1 10); do
        kill -0 "$FOOT_PID" 2>/dev/null || break
        sleep 0.05
    done
    if kill -0 "$FOOT_PID" 2>/dev/null; then
        kill -TERM "$FOOT_PID" 2>/dev/null || true
    fi
fi

# Allow rustid to process the window-closed event and commit its unfocused dock frame.
sleep 0.3
umbriel settle >/dev/null 2>&1 || true
assert_bar_mapped_full_height "after-close"
echo "[Check 2b] PASS: bar width (${INITIAL_BAR_W}px) and exclusive_zone (${INITIAL_BAR_EX}px) stayed identical before, during, and after pinned dock focus."

# ---------------------------------------------------------------------------
# Check 3: Automatic file-watcher reload on style.css content mutation (< 2s)
# ---------------------------------------------------------------------------
cp "$CFG_DIR/style.css" "$WORK_DIR/style.css.orig"
RELOADS_BEFORE="$(jq -r '.config_reloads' <<<"$("$RUSTICTL_BIN" status --json)")"
printf '\n/* reload test */\n.rusti-bar { opacity: 0.99; }\n' >>"$CFG_DIR/style.css"

WATCH_OK=0
RELOADS_AFTER="$RELOADS_BEFORE"
for _ in $(seq 1 20); do
    sleep 0.1
    ST="$("$RUSTICTL_BIN" status --json)"
    RELOADS_AFTER="$(jq -r '.config_reloads' <<<"$ST")"
    LAST_ERR="$(jq -r '.last_error // empty' <<<"$ST")"
    if ((RELOADS_AFTER > RELOADS_BEFORE)); then
        if [[ -n "$LAST_ERR" ]]; then
            echo "FAIL [Check 3]: file-watcher reload reported last_error='$LAST_ERR'" >&2
            exit 1
        fi
        WATCH_OK=1
        break
    fi
done
if ((WATCH_OK != 1)); then
    echo "FAIL [Check 3]: config_reloads did not increment within 2s (stayed at $RELOADS_BEFORE)" >&2
    exit 1
fi
echo "[Check 3] PASS: automatic file-watcher reload succeeded (config_reloads: $RELOADS_BEFORE -> $RELOADS_AFTER, last_error=null)."

# Restore original style.css before error tests & screenshot.
cp "$WORK_DIR/style.css.orig" "$CFG_DIR/style.css"
sleep 0.3
"$RUSTICTL_BIN" reload >/dev/null

# ---------------------------------------------------------------------------
# Check 4: Malformed TOML and malformed CSS resilience + recovery
# ---------------------------------------------------------------------------
cp "$CFG_DIR/config.toml" "$WORK_DIR/config.toml.orig"

cat >"$CFG_DIR/config.toml" <<'BAD_TOML'
[bar
width = "not-a-number"
BAD_TOML

if "$RUSTICTL_BIN" reload >/dev/null 2>&1; then
    echo "FAIL [Check 4a]: rustictl reload unexpectedly succeeded on malformed config.toml" >&2
    exit 1
fi
if ! kill -0 "$RUSTID_PID" 2>/dev/null; then
    echo "FAIL [Check 4a]: rustid crashed on malformed config.toml" >&2
    exit 1
fi
TOML_ERR_STATUS="$("$RUSTICTL_BIN" status --json)"
TOML_LAST_ERR="$(jq -r '.last_error // empty' <<<"$TOML_ERR_STATUS")"
if [[ -z "$TOML_LAST_ERR" ]]; then
    echo "FAIL [Check 4a]: expected non-null last_error after malformed TOML: $TOML_ERR_STATUS" >&2
    exit 1
fi

cp "$WORK_DIR/config.toml.orig" "$CFG_DIR/config.toml"
sleep 0.3
"$RUSTICTL_BIN" reload >/dev/null
TOML_RECOVERED_STATUS="$("$RUSTICTL_BIN" status --json)"
if ! jq -e '.last_error == null' <<<"$TOML_RECOVERED_STATUS" >/dev/null; then
    echo "FAIL [Check 4a]: last_error did not clear after restoring valid config.toml: $TOML_RECOVERED_STATUS" >&2
    exit 1
fi
echo "[Check 4a] PASS: malformed TOML kept rustid alive, reported last_error, and cleared on restore."

cat >"$CFG_DIR/style.css" <<'BAD_CSS'
.rusti-bar { background-color: ; }
BAD_CSS

if "$RUSTICTL_BIN" reload >/dev/null 2>&1; then
    echo "FAIL [Check 4b]: rustictl reload unexpectedly succeeded on malformed style.css" >&2
    exit 1
fi
if ! kill -0 "$RUSTID_PID" 2>/dev/null; then
    echo "FAIL [Check 4b]: rustid crashed on malformed style.css" >&2
    exit 1
fi
CSS_ERR_STATUS="$("$RUSTICTL_BIN" status --json)"
CSS_LAST_ERR="$(jq -r '.last_error // empty' <<<"$CSS_ERR_STATUS")"
if [[ -z "$CSS_LAST_ERR" ]]; then
    echo "FAIL [Check 4b]: expected non-null last_error after malformed CSS: $CSS_ERR_STATUS" >&2
    exit 1
fi

cp "$WORK_DIR/style.css.orig" "$CFG_DIR/style.css"
sleep 0.3
"$RUSTICTL_BIN" reload >/dev/null
CSS_RECOVERED_STATUS="$("$RUSTICTL_BIN" status --json)"
if ! jq -e '.last_error == null' <<<"$CSS_RECOVERED_STATUS" >/dev/null; then
    echo "FAIL [Check 4b]: last_error did not clear after restoring valid style.css: $CSS_RECOVERED_STATUS" >&2
    exit 1
fi
echo "[Check 4b] PASS: malformed CSS kept rustid alive, reported last_error, and cleared on restore."

# ---------------------------------------------------------------------------
# Check 5: Capture PNG screenshot of the isolated output
# ---------------------------------------------------------------------------
umbriel settle >/dev/null 2>&1 || true
sleep 0.2
if [[ -n "$SCREENSHOT_PATH" ]]; then
    mkdir -p "$(dirname "$SCREENSHOT_PATH")"
    grim -o "$OUTPUT_NAME" "$SCREENSHOT_PATH"
    python3 - "$SCREENSHOT_PATH" <<'PY'
import os, sys
path = sys.argv[1]
size = os.path.getsize(path)
with open(path, "rb") as f:
    sig = f.read(8)
if sig != b"\x89PNG\r\n\x1a\n" or size < 1000:
    sys.exit(f"invalid PNG screenshot at {path} (size={size}, sig={sig!r})")
print(f"[Check 5] PASS: captured PNG screenshot ({size} bytes) -> {path}")
PY
else
    echo "[Check 5] SKIPPED: SCREENSHOT_PATH is empty."
fi

# ---------------------------------------------------------------------------
# Check 6: Idle resource measurement (RSS, PSS, CPU %, NVIDIA maps)
# ---------------------------------------------------------------------------
echo "[Check 6] Measuring ${IDLE_SECS}s idle window on rustid (pid=$RUSTID_PID)..."
sleep 1

python3 - "$RUSTID_PID" "$IDLE_SECS" "$RUSTI_ALLOW_NVIDIA_DIAG" "$DIAG_BYPASS_MARKER" <<'PY'
import os, sys, time

pid = int(sys.argv[1])
idle_secs = int(sys.argv[2])
allow_nv_diag = sys.argv[3] == "1"
diag_marker = sys.argv[4]
clk_tck = os.sysconf("SC_CLK_TCK")

def read_cpu_ticks(p: int) -> int:
    with open(f"/proc/{p}/stat", "r", encoding="utf-8") as f:
        data = f.read()
    # Parse after the last ')' so comm with spaces/parens cannot shift indices.
    after_comm = data[data.rfind(")") + 2:].split()
    # Field 14 (utime) is index 11 after state (field 3 -> index 0); field 15 (stime) is index 12.
    utime = int(after_comm[11])
    stime = int(after_comm[12])
    return utime + stime

def read_smaps_kib(p: int) -> tuple[int, int]:
    rss = 0
    pss = 0
    with open(f"/proc/{p}/smaps_rollup", "r", encoding="utf-8") as f:
        for line in f:
            if line.startswith("Rss:"):
                rss = int(line.split()[1])
            elif line.startswith("Pss:"):
                pss = int(line.split()[1])
    return rss, pss

def read_nvidia_maps(p: int) -> list[str]:
    matches = []
    with open(f"/proc/{p}/maps", "r", encoding="utf-8") as f:
        for line in f:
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
    print(f"FAIL [Check 6]: RSS {rss_kib} KiB >= 122880 KiB (120 MiB)", file=sys.stderr)
    failed = True
if cpu_pct >= 0.2:
    print(f"FAIL [Check 6]: idle CPU {cpu_pct:.4f}% >= 0.2%", file=sys.stderr)
    failed = True
if nv_count > 0:
    unique_paths = sorted({m.split()[-1] for m in nv_matches if m.split()})
    print(f"  NVIDIA mapped paths ({len(unique_paths)} unique): {', '.join(unique_paths[:10])}")
    if allow_nv_diag:
        diag_bypass = True
        with open(diag_marker, "w", encoding="utf-8") as f:
            f.write(f"nvidia_maps={nv_count}\n")
        print("  DIAGNOSTIC NOTE: NVIDIA map gate bypassed via RUSTI_ALLOW_NVIDIA_DIAG=1 (not a gate pass).")
    else:
        print(f"FAIL [Check 6]: found {nv_count} NVIDIA mappings in /proc/{pid}/maps", file=sys.stderr)
        failed = True

if failed:
    sys.exit(1)
if diag_bypass:
    print("[Check 6] DIAGNOSTIC: idle checks finished with NVIDIA bypass active (not a gate pass).")
else:
    print("[Check 6] PASS: idle memory, CPU, and GPU mapping checks passed.")
PY

# ---------------------------------------------------------------------------
# Check 7a: Clean rustid shutdown via rustictl quit, socket removal & Umbriel stop
# ---------------------------------------------------------------------------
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
    echo "FAIL [Check 7]: rustid did not exit within 5s after rustictl quit" >&2
    exit 1
fi

set +e
wait "$RUSTID_PID"
RUSTID_RC=$?
set -e
RUSTID_PID=""

if ((RUSTID_RC != 0)); then
    echo "FAIL [Check 7]: rustid exited with non-zero status $RUSTID_RC" >&2
    exit 1
fi

if [[ -e "$RUSTI_CONTROL_SOCKET" ]]; then
    echo "FAIL [Check 7]: control socket was not removed on clean shutdown: $RUSTI_CONTROL_SOCKET" >&2
    exit 1
fi

# Stop headless Umbriel cleanly before exiting the private dbus-run-session.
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
    echo "FAIL [Check 7]: isolated Umbriel did not exit within 5s after SIGTERM" >&2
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
    "$RUSTI_RENDERER" "$RUSTI_ALLOW_NVIDIA_DIAG" "$SCREENSHOT_PATH" "$DIAG_BYPASS_MARKER" &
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
# Check 7b: Assert zero surviving processes in isolated runtime dir and no isolated-session markers in the live host log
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
            with open(f"/proc/{pid}/environ", "rb") as f:
                env_bytes = f.read()
        except OSError:
            continue
        if needle in env_bytes.split(b"\0"):
            try:
                with open(f"/proc/{pid}/cmdline", "rb") as f:
                    cmd = f.read().replace(b"\0", b" ").decode("utf-8", errors="replace").strip()
            except OSError:
                cmd = "<exited>"
            survivors.append((pid, cmd))
    return survivors

# Allow brief settle time for dbus-daemon to finish exiting after dbus-run-session returns.
deadline = time.monotonic() + 2.0
survivors = find_survivors()
while survivors and time.monotonic() < deadline:
    time.sleep(0.1)
    survivors = find_survivors()

if survivors:
    details = ", ".join(f"pid={pid} ({cmd})" for pid, cmd in survivors)
    print(f"FAIL [Check 7]: lingering processes remain in {rt_dir}: {details}", file=sys.stderr)
    sys.exit(1)
PY

ISOLATED_UMBRIEL_LOG="$CACHE_DIR/umbriel/umbriel.log"
if [[ ! -s "$ISOLATED_UMBRIEL_LOG" ]]; then
    echo "FAIL [Check 7]: isolated Umbriel log missing or empty at $ISOLATED_UMBRIEL_LOG" >&2
    exit 1
fi
ISOLATED_LOG_BYTES="$(stat -c %s "$ISOLATED_UMBRIEL_LOG")"

verify_host_log_isolation() {
    local host_log="$1"
    local existed_before="$2"
    local size_before="$3"
    local inode_before="$4"
    local work_dir="$5"

    python3 - "$host_log" "$existed_before" "$size_before" "$inode_before" "$work_dir" <<'PY'
import os, sys

host_log = sys.argv[1]
existed_before = sys.argv[2] == "1"
size_before = int(sys.argv[3])
inode_before = int(sys.argv[4])
work_dir = sys.argv[5]
markers = [work_dir, "HEADLESS-1", "rusti-bar"]

if not os.path.isfile(host_log):
    sys.exit(0)

st = os.stat(host_log)
size_after = st.st_size
inode_after = st.st_ino

if existed_before and inode_after == inode_before and size_after == size_before:
    sys.exit(0)

rotated_or_new = (not existed_before) or (inode_after != inode_before) or (size_after < size_before)
offset = 0 if rotated_or_new else size_before

with open(host_log, "rb") as f:
    if offset > 0:
        f.seek(offset)
    delta = f.read().decode("utf-8", errors="replace")

hits = [m for m in markers if m in delta]
if hits:
    print(
        f"FAIL [Check 7]: live host Umbriel log ({host_log}) recorded isolated-session marker(s): {', '.join(hits)}",
        file=sys.stderr,
    )
    sys.exit(1)

if rotated_or_new:
    print(
        f"[Check 7] info: live host umbriel.log rotated/created ({size_after} bytes) with 0 isolated-session markers."
    )
else:
    print(
        f"[Check 7] info: live host umbriel.log grew ({size_before} -> {size_after} bytes) with 0 isolated-session markers."
    )
PY
}

verify_host_log_isolation \
    "$HOST_UMBRIEL_LOG" \
    "$HOST_LOG_EXISTED_BEFORE" \
    "$HOST_LOG_SIZE_BEFORE" \
    "$HOST_LOG_INODE_BEFORE" \
    "$WORK_DIR"

echo "[Check 7] PASS: rustictl quit exited cleanly (rc=0), control socket removed, 0 surviving isolated processes, isolated umbriel.log verified (${ISOLATED_LOG_BYTES} bytes), 0 isolated markers in live host log."

if [[ -f "$DIAG_BYPASS_MARKER" ]]; then
    echo "DIAGNOSTIC RUN (NVIDIA bypass active) — NOT a gate pass"
    exit 2
fi

echo "=== ALL M1 CHECKS PASSED (renderer=$RUSTI_RENDERER) ==="
