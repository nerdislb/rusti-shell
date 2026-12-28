#!/usr/bin/env python3
"""Exercise volume and brightness OSD during rapid input with private fixtures.

Never touches the host desktop session, host PipeWire/PulseAudio, host D-Bus,
or real `/sys/class/backlight` hardware.

Use `--fixtures-only` on hosts without Umbriel to verify the private `pactl`
and mock `org.freedesktop.login1` sysfs fixtures offline.
"""
import argparse
import io
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import socket
import struct
import subprocess as sp
import sys
import tempfile
import threading
import time
import tomllib

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/release"


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def until(check, label, seconds=6.0):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(0.04)
    raise RuntimeError(f"timeout: {label}")


def stop(child):
    if child.poll() is None:
        child.terminate()
        try:
            child.wait(timeout=3)
        except sp.TimeoutExpired:
            child.kill()
            child.wait(timeout=3)


def read_audio_state(state_path: Path) -> dict:
    data = {}
    for line in state_path.read_text(encoding="utf-8").splitlines():
        if "=" in line:
            key, val = line.split("=", 1)
            data[key] = val
    return {
        "volume": int(data["VOL"]),
        "muted": data["MUTE"] == "true",
        "mic_muted": data["MIC"] == "true",
        "sink": data["SINK"],
    }


def write_private_pactl(
    path: Path,
    state_path: Path,
    lock_path: Path,
    events_path: Path,
    pid_path: Path,
):
    """Install a fast POSIX /bin/sh + flock pactl fixture (~1-2 ms/call)."""
    state_path.write_text(
        "VOL=40\nMUTE=false\nMIC=false\nSINK=private-stub-sink\n",
        encoding="utf-8",
    )
    events_path.write_text("", encoding="utf-8")
    script = f"""#!/bin/sh
set -eu
STATE={shlex.quote(str(state_path))}
LOCK={shlex.quote(str(lock_path))}
EVENTS={shlex.quote(str(events_path))}
PID={shlex.quote(str(pid_path))}

if [ "${{1:-}}" = "subscribe" ]; then
  printf '%s\\n' "$$" > "$PID.tmp.$$"
  mv -f "$PID.tmp.$$" "$PID"
  exec tail -n 0 -f "$EVENTS"
fi

save_state() {{
  printf 'VOL=%s\\nMUTE=%s\\nMIC=%s\\nSINK=%s\\n' "$VOL" "$MUTE" "$MIC" "$SINK" > "$STATE.tmp.$$"
  mv -f "$STATE.tmp.$$" "$STATE"
}}

(
  flock -x 9
  . "$STATE"
  case "${{1:-}}" in
    --format=json)
      if [ "${{2:-}}" = "list" ] && [ "${{3:-}}" = "sinks" ]; then
        VAL=$(( (VOL * 65536 + 50) / 100 ))
        printf '[{{"index":1,"name":"%s","description":"Private Fixture Sink","mute":%s,"volume":{{"front-left":{{"value":%d,"value_percent":"%d%%"}},"front-right":{{"value":%d,"value_percent":"%d%%"}}}}}}]\\n' \
          "$SINK" "$MUTE" "$VAL" "$VOL" "$VAL" "$VOL"
      else
        exit 1
      fi
      ;;
    get-default-sink)
      printf '%s\\n' "$SINK"
      ;;
    get-source-mute)
      if [ "$MIC" = "true" ]; then
        printf 'Mute: yes\\n'
      else
        printf 'Mute: no\\n'
      fi
      ;;
    set-sink-volume)
      PCT="${{3%\\%}}"
      case "$PCT" in
        ''|*[!0-9]*) exit 1 ;;
      esac
      if [ "$PCT" -gt 150 ]; then PCT=150; fi
      VOL="$PCT"
      save_state
      printf "Event 'change' on sink #1\\n" >> "$EVENTS"
      ;;
    set-sink-mute)
      [ "${{3:-}}" = "toggle" ] || exit 1
      if [ "$MUTE" = "true" ]; then MUTE=false; else MUTE=true; fi
      save_state
      printf "Event 'change' on sink #1\\n" >> "$EVENTS"
      ;;
    set-source-mute)
      [ "${{3:-}}" = "toggle" ] || exit 1
      if [ "$MIC" = "true" ]; then MIC=false; else MIC=true; fi
      save_state
      printf "Event 'change' on source #2\\n" >> "$EVENTS"
      ;;
    set-default-sink)
      SINK="$2"
      save_state
      printf "Event 'change' on server #0\\n" >> "$EVENTS"
      ;;
    *)
      printf 'unexpected pactl args: %s\\n' "$*" >&2
      exit 1
      ;;
  esac
) 9>"$LOCK"
"""
    path.write_text(script, encoding="utf-8")
    path.chmod(0o700)


def write_mock_logind_script(path: Path):
    script = """#!/usr/bin/python3 -I
import os
from pathlib import Path
import signal
import sys
import gi

gi.require_version("Gio", "2.0")
gi.require_version("GLib", "2.0")
from gi.repository import Gio, GLib

XML = '''
<node>
  <interface name="org.freedesktop.login1.Session">
    <method name="SetBrightness">
      <arg type="s" name="subsystem" direction="in"/>
      <arg type="s" name="name" direction="in"/>
      <arg type="u" name="brightness" direction="in"/>
    </method>
    <property name="Active" type="b" access="read"/>
    <property name="LockedHint" type="b" access="read"/>
  </interface>
  <interface name="org.freedesktop.login1.Manager">
    <method name="GetSession"><arg type="s" direction="in"/><arg type="o" direction="out"/></method>
  </interface>
</node>
'''


def atomic_write(path: Path, text: str):
    tmp = path.parent / f".{path.name}.tmp.{os.getpid()}"
    tmp.write_text(text, encoding="utf-8")
    os.replace(tmp, path)


def main():
    bus_addr = sys.argv[1]
    backlight_root = Path(sys.argv[2])
    ready_file = Path(sys.argv[3])
    conn = Gio.DBusConnection.new_for_address_sync(
        bus_addr,
        Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT
        | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION,
        None,
        None,
    )
    info = Gio.DBusNodeInfo.new_for_xml(XML)

    def on_method_call(_conn, _sender, _path, _iface, method, params, invocation):
        if method != "SetBrightness":
            invocation.return_dbus_error("org.freedesktop.DBus.Error.UnknownMethod", method)
            return
        subsystem, name, value = params.unpack()
        if subsystem != "backlight" or "/" in name or name in ("", ".", ".."):
            invocation.return_dbus_error("org.freedesktop.DBus.Error.InvalidArgs", "bad backlight args")
            return
        dev_dir = backlight_root / name
        if not dev_dir.is_dir():
            invocation.return_dbus_error("org.freedesktop.DBus.Error.InvalidArgs", "unknown device")
            return
        atomic_write(dev_dir / "brightness", f"{int(value)}\\n")
        invocation.return_value(None)

    session = "/org/freedesktop/login1/session/auto"

    def get_session(_conn, _sender, _path, _iface, method, params, invocation):
        assert method == "GetSession" and params.unpack() == ("ember-test",)
        invocation.return_value(GLib.Variant("(o)", (session,)))

    def check_lock():
        nonlocal locked
        now = Path("locked").exists()
        if now != locked:
            locked = now
            conn.emit_signal(None, session, "org.freedesktop.DBus.Properties", "PropertiesChanged",
                             GLib.Variant("(sa{sv}as)", ("org.freedesktop.login1.Session",
                                                         {"LockedHint": GLib.Variant("b", now)}, [])))
        return True

    locked = False
    if os.environ.get("XDG_SESSION_ID") == "ember-test":
        conn.register_object("/org/freedesktop/login1", info.interfaces[1], get_session, None, None)
        GLib.timeout_add(15, check_lock)
    conn.register_object(session, info.interfaces[0], on_method_call,
                         lambda *args: GLib.Variant("b", args[-1] == "Active" or locked), None)
    loop = GLib.MainLoop()

    def on_acquired(_conn, _name):
        atomic_write(ready_file, str(os.getpid()))

    Gio.bus_own_name_on_connection(
        conn,
        "org.freedesktop.login1",
        Gio.BusNameOwnerFlags.NONE,
        on_acquired,
        None,
    )
    for sig in (signal.SIGTERM, signal.SIGINT):
        GLib.unix_signal_add(GLib.PRIORITY_DEFAULT, sig, loop.quit)
    loop.run()


if __name__ == "__main__":
    main()
"""
    path.write_text(script, encoding="utf-8")
    path.chmod(0o700)


def start_private_bus(work: Path, rt: Path, env: dict, children: list):
    bus_addr = f"unix:path={rt / 'bus'}"
    (work / "bus.conf").write_text(
        f"""<busconfig><type>session</type><listen>{bus_addr}</listen>
<auth>EXTERNAL</auth><policy context="default"><allow send_destination="*"/>
<allow receive_sender="*"/><allow own="*"/></policy></busconfig>""",
        encoding="utf-8",
    )
    with (work / "bus.log").open("wb") as log:
        child = sp.Popen(
            ["dbus-daemon", "--nofork", f"--config-file={work / 'bus.conf'}"],
            cwd=work,
            env=env,
            stdin=sp.DEVNULL,
            stdout=log,
            stderr=log,
        )
    children.append(child)
    until(lambda: (rt / "bus").is_socket(), "private dbus-daemon")
    return bus_addr


def verify_fixtures_only(work: Path, children: list):
    for subdir in ("bin", "runtime", "backlight/intel_backlight"):
        (work / subdir).mkdir(parents=True, mode=0o700, exist_ok=True)
    rt = work / "runtime"
    bl_root = work / "backlight"
    bl_dev = bl_root / "intel_backlight"
    (bl_dev / "max_brightness").write_text("1000\n", encoding="utf-8")
    (bl_dev / "brightness").write_text("500\n", encoding="utf-8")

    state_path = work / "audio-state.env"
    lock_path = work / "audio-state.lock"
    events_path = work / "audio-events.log"
    pid_path = work / "audio-sub.pid"
    fake_pactl = work / "bin/pactl"
    write_private_pactl(fake_pactl, state_path, lock_path, events_path, pid_path)

    env = {
        "PATH": f"{work / 'bin'}:/usr/bin:/bin",
        "HOME": str(work),
        "TMPDIR": str(work),
        "LANG": "C.UTF-8",
        "XDG_RUNTIME_DIR": str(rt),
    }
    require(shutil.which("pactl", path=env["PATH"]) == str(fake_pactl), "pactl isolation failed")

    # 1. Verify fast private pactl subscribe + rapid mutations + clean child teardown.
    sub = sp.Popen(
        [str(fake_pactl), "subscribe"],
        cwd=work,
        env=env,
        stdin=sp.DEVNULL,
        stdout=sp.PIPE,
        stderr=sp.PIPE,
        text=True,
    )
    children.append(sub)
    until(pid_path.is_file, "private pactl subscribe startup")
    sub_pid = int(pid_path.read_text(encoding="utf-8").strip())
    until(
        lambda: (Path("/proc") / str(sub_pid) / "comm").is_file()
        and (Path("/proc") / str(sub_pid) / "comm").read_text(encoding="utf-8").strip() == "tail",
        "private pactl subscribe exec tail",
    )
    time.sleep(0.05)

    lines = []

    def reader():
        assert sub.stdout is not None
        for line in sub.stdout:
            lines.append(line.strip())

    t = threading.Thread(target=reader, daemon=True)
    t.start()

    for args in [
        ["set-sink-volume", "@DEFAULT_SINK@", "55%"],
        ["set-sink-volume", "@DEFAULT_SINK@", "70%"],
        ["set-sink-volume", "@DEFAULT_SINK@", "60%"],
        ["set-sink-mute", "@DEFAULT_SINK@", "toggle"],
        ["set-source-mute", "@DEFAULT_SOURCE@", "toggle"],
        ["set-sink-mute", "@DEFAULT_SINK@", "toggle"],
    ]:
        sp.run([str(fake_pactl), *args], cwd=work, env=env, check=True, timeout=5)

    until(lambda: len(lines) >= 6, "private pactl subscribe events")
    sinks = json.loads(
        sp.check_output(
            [str(fake_pactl), "--format=json", "list", "sinks"],
            cwd=work,
            env=env,
            text=True,
            timeout=5,
        )
    )
    require(sinks[0]["volume"]["front-left"]["value_percent"] == "60%", f"bad sink volume: {sinks}")
    require(sinks[0]["mute"] is False, f"expected unmuted sink: {sinks}")
    mic = sp.check_output(
        [str(fake_pactl), "get-source-mute", "@DEFAULT_SOURCE@"],
        cwd=work,
        env=env,
        text=True,
        timeout=5,
    ).strip()
    require(mic == "Mute: yes", f"expected muted mic, got {mic!r}")
    require(
        read_audio_state(state_path)
        == {"volume": 60, "muted": False, "mic_muted": True, "sink": "private-stub-sink"},
        "audio state mismatch",
    )

    stop(sub)
    t.join(timeout=2)
    require(not (Path("/proc") / str(sub_pid)).exists(), "private pactl subscribe child not reaped")

    # 2. Verify private D-Bus mock org.freedesktop.login1 SetBrightness updates temp sysfs atomically.
    bus_addr = start_private_bus(work, rt, env, children)
    mock_logind = work / "bin/mock-logind"
    write_mock_logind_script(mock_logind)
    logind_ready = work / "logind.pid"
    with (work / "logind.log").open("wb") as log:
        logind_proc = sp.Popen(
            ["/usr/bin/python3", "-I", str(mock_logind), bus_addr, str(bl_root), str(logind_ready)],
            cwd=work,
            env=env,
            stdin=sp.DEVNULL,
            stdout=log,
            stderr=log,
        )
    children.append(logind_proc)
    until(logind_ready.is_file, "mock logind bus ownership")

    import gi

    gi.require_version("Gio", "2.0")
    gi.require_version("GLib", "2.0")
    from gi.repository import Gio, GLib

    conn = Gio.DBusConnection.new_for_address_sync(
        bus_addr,
        Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT
        | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION,
        None,
        None,
    )
    for raw_target in (650, 800, 450, 250):
        conn.call_sync(
            "org.freedesktop.login1",
            "/org/freedesktop/login1/session/auto",
            "org.freedesktop.login1.Session",
            "SetBrightness",
            GLib.Variant("(ssu)", ("backlight", "intel_backlight", raw_target)),
            None,
            Gio.DBusCallFlags.NONE,
            3000,
            None,
        )
    final_raw = int((bl_dev / "brightness").read_text(encoding="utf-8").strip())
    require(final_raw == 250, f"expected private sysfs brightness 250, got {final_raw}")
    stop(logind_proc)
    print("OSD rapid-input offline fixtures (private pactl + mock logind sysfs): OK")


def idle_cpu_check(pid: int, seconds: int):
    proc = Path("/proc") / str(pid)

    def ticks():
        fields = (proc / "stat").read_text(encoding="utf-8").rsplit(")", 1)[1].split()
        return int(fields[11]) + int(fields[12])

    start = time.monotonic()
    initial = ticks()
    time.sleep(seconds)
    cpu = 100.0 * (ticks() - initial) / os.sysconf("SC_CLK_TCK") / (time.monotonic() - start)
    mem = {
        k: int(v)
        for k, v in re.findall(
            r"^(Rss|Pss):\s+(\d+)", (proc / "smaps_rollup").read_text(encoding="utf-8"), re.M
        )
    }
    require("nvidia" not in (proc / "maps").read_text(encoding="utf-8").lower(), "NVIDIA mapping")
    print(f"Post-hide {seconds}s idle: RSS={mem['Rss']/1024:.2f} MiB PSS={mem['Pss']/1024:.2f} MiB CPU={cpu:.4f}%")
    require(cpu < 0.2 and mem["Rss"] < 120 * 1024, f"post-hide idle budget exceeded: cpu={cpu:.4f}% rss={mem['Rss']}")


class VirtualPointer:
    """Minimal isolated Wayland virtual pointer bound before triggering transient overlays."""

    def __init__(self, rt: Path, wayland_display: str, compositor_pid: int, width: int, height: int):
        self.width = width
        self.height = height
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(3)
        self.sock.connect(str(rt / wayland_display))
        peer = struct.unpack("3i", self.sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
        require(peer[:2] == (compositor_pid, os.getuid()), "unexpected Wayland compositor peer")
        self._wire(1, 1, self._args(2))
        self._wire(1, 0, self._args(3))
        ptr_mgr = None
        with self.sock.makefile("rb") as reader:
            while True:
                obj, header = struct.unpack("II", reader.read(8))
                data = reader.read((header >> 16) - 8)
                if obj == 3:
                    break
                if obj == 2 and data[8:].startswith(b"zwlr_virtual_pointer_manager_v1\0"):
                    ptr_mgr = data[:-4] + self._args(1, 4)
        require(ptr_mgr is not None, "headless Umbriel missing zwlr_virtual_pointer_manager_v1")
        self._wire(2, 0, ptr_mgr)
        self._wire(4, 0, self._args(0, 5))
        # Allow rustid to bind wl_pointer after wl_seat.capabilities updates.
        time.sleep(0.2)

    def _wire(self, oid, op, payload=b""):
        self.sock.sendall(struct.pack("II", oid, op + ((8 + len(payload)) << 16)) + payload)

    @staticmethod
    def _args(*vals):
        return struct.pack("I" * len(vals), *vals)

    @staticmethod
    def _now():
        return int(time.monotonic() * 1000) & 0xFFFFFFFF

    def click(self, x: int, y: int):
        self._wire(5, 1, self._args(self._now(), x, y, self.width, self.height))
        self._wire(5, 4)
        time.sleep(0.05)
        for down in (1, 0):
            self._wire(5, 2, self._args(self._now(), 272, down))
            self._wire(5, 4)
            time.sleep(0.05)

    def close(self):
        self.sock.close()


def configure_osd_test_toml(plain: str) -> str:
    parsed = tomllib.loads(plain)
    require(not parsed.get("widgets"), "remove local widget definitions before testing")
    require("services" in parsed, "expected [services] table in config/config.toml")
    out = re.sub(r"osd_timeout_ms\s*=\s*\d+", "osd_timeout_ms = 600", plain)
    out = re.sub(r"brightness_step_percent\s*=\s*\d+", "brightness_step_percent = 25", out)
    out = re.sub(r"audio_step_percent\s*=\s*\d+", "audio_step_percent = 5", out)
    checked = tomllib.loads(out)
    require(checked["services"]["osd_timeout_ms"] == 600, "failed to configure osd_timeout_ms")
    require(checked["services"]["brightness_step_percent"] == 25, "failed to configure brightness_step_percent")
    return out


def run_full_compositor_check(work: Path, children: list, idle_secs: int):
    from PIL import Image

    require(re.fullmatch(r"[/a-zA-Z0-9._-]+", str(work)) and len(str(work)) < 78, "unsafe or long TMPDIR")
    require((BIN / "rustid").is_file() and (BIN / "rustictl").is_file(), "build release binaries first: cargo build --release")
    source = ROOT / "config"
    plain = (source / "config.toml").read_text(encoding="utf-8")
    dev_text = (source / "dev-umbriel.toml").read_text(encoding="utf-8")
    dev_config = tomllib.loads(dev_text)
    require(
        dev_config["general"]["autostart"] == [] and "include" not in dev_config,
        "refusing dev config with autostart or includes",
    )

    for subdir in ("bin", "cache", "state", "home", "config/rusti", "runtime", "data", "backlight/intel_backlight"):
        (work / subdir).mkdir(parents=True, mode=0o700, exist_ok=True)
    rt = work / "runtime"
    cfg_dir = work / "config/rusti"
    bl_root = work / "backlight"
    bl_dev = bl_root / "intel_backlight"
    (bl_dev / "max_brightness").write_text("1000\n", encoding="utf-8")
    (bl_dev / "brightness").write_text("500\n", encoding="utf-8")

    node = next(
        (
            p
            for p in Path("/dev/dri").glob("renderD*")
            if (Path("/sys/class/drm") / p.name / "device/vendor").read_text(encoding="utf-8").strip() != "0x10de"
        ),
        None,
    )
    require(node is not None, "no non-NVIDIA DRM render node found")

    bus_addr = f"unix:path={rt / 'bus'}"
    env = {
        "PATH": f"{work / 'bin'}:{BIN}:/usr/bin:/bin",
        "HOME": str(work / "home"),
        "TMPDIR": str(work),
        "LANG": "C.UTF-8",
        "XDG_RUNTIME_DIR": str(rt),
        "XDG_DATA_HOME": str(work / "data"),
        "XDG_CACHE_HOME": str(work / "cache"),
        "XDG_STATE_HOME": str(work / "state"),
        "XDG_CONFIG_HOME": str(work / "config"),
        "RUSTI_CONFIG_DIR": str(cfg_dir),
        "RUSTI_CONTROL_SOCKET": str(rt / "ctl"),
        "RUSTI_BACKLIGHT_ROOT": str(bl_root),
        "RUSTI_RENDERER": "cairo",
        "GTK_A11Y": "none",
        "NO_AT_BRIDGE": "1",
        "GDK_BACKEND": "wayland",
        "WLR_BACKENDS": "headless",
        "WLR_LIBINPUT_NO_DEVICES": "1",
        "WLR_RENDER_DRM_DEVICE": str(node),
        "DBUS_SESSION_BUS_ADDRESS": bus_addr,
        "DBUS_SYSTEM_BUS_ADDRESS": bus_addr,
    }

    def run(*args, success=True):
        proc = sp.run(args, cwd=work, env=env, capture_output=True, timeout=5)
        require((proc.returncode == 0) == success, f"{args[0]}: rc={proc.returncode} stderr={proc.stderr[:320]!r}")
        return proc.stdout

    def start(name, *args):
        with (work / f"{name}.log").open("wb") as log:
            child = sp.Popen(args, cwd=work, env=env, stdin=sp.DEVNULL, stdout=log, stderr=log)
        children.append(child)
        return child

    def ctl(*args, **kwargs):
        return run(BIN / "rustictl", *args, **kwargs)

    start_private_bus(work, rt, env, children)

    state_path = work / "audio-state.env"
    lock_path = work / "audio-state.lock"
    events_path = work / "audio-events.log"
    pid_path = work / "audio-sub.pid"
    fake_pactl = work / "bin/pactl"
    write_private_pactl(fake_pactl, state_path, lock_path, events_path, pid_path)
    require(shutil.which("pactl", path=env["PATH"]) == str(fake_pactl), "audio isolation failed")

    mock_logind = work / "bin/mock-logind"
    write_mock_logind_script(mock_logind)
    logind_ready = work / "logind.pid"
    start("logind", "/usr/bin/python3", "-I", str(mock_logind), bus_addr, str(bl_root), str(logind_ready))
    until(logind_ready.is_file, "private mock logind")

    for name in ("theme.toml", "style.css"):
        shutil.copyfile(source / name, cfg_dir / name)
    with (cfg_dir / "style.css").open("a", encoding="utf-8") as style:
        # High-contrast probe colors on the isolated temp stylesheet let grim verify
        # the actual rendered progress bar fill and muted state on screen.
        style.write(
            "\n"
            ".rusti-osd .osd-icon { background-color: #f30fc9; }\n"
            ".rusti-osd .osd-progress trough { background-color: #1020f0; }\n"
            ".rusti-osd .osd-progress progress { background-color: #f02010; }\n"
            ".rusti-osd.muted .osd-progress trough { background-color: #20d080; }\n"
        )
    (cfg_dir / "config.toml").write_text(configure_osd_test_toml(plain), encoding="utf-8")

    dev_cfg = work / "dev-umbriel.toml"
    dev_cfg.write_text(dev_text, encoding="utf-8")
    compositor = start("umbriel", "umbriel", "-c", dev_cfg)
    sock = until(lambda: next((s for s in rt.glob("umbriel-wayland-*.sock") if s.is_socket()), None), "private Umbriel IPC")
    display = sock.stem.removeprefix("umbriel-")
    require((rt / display).is_socket(), "no private Wayland display")
    env.update(UMBRIEL_SOCKET=str(sock), WAYLAND_DISPLAY=display)

    outputs = json.loads(run("umbriel", "outputs", "--json"))
    require(len(outputs) == 1 and outputs[0]["name"].startswith("HEADLESS-"), f"expected one virtual output: {outputs}")
    output_name = outputs[0]["name"]
    logical = outputs[0].get("logical_size") or {}
    out_w = int(logical.get("width") or outputs[0].get("width", 1280))
    out_h = int(logical.get("height") or outputs[0].get("height", 720))

    daemon = start("rustid", BIN / "rustid")
    until(lambda: (rt / "ctl").is_socket(), "private rustid socket")
    until(pid_path.is_file, "private pactl subscribe fixture")
    audio_pid = int(pid_path.read_text(encoding="utf-8").strip())
    audio_proc = Path("/proc") / str(audio_pid)
    require(
        f"XDG_RUNTIME_DIR={rt}".encode() in (audio_proc / "environ").read_bytes().split(b"\0"),
        "non-private audio fixture process",
    )

    def mapped(namespace):
        return [
            layer
            for layer in json.loads(run("umbriel", "layers", "--json"))
            if layer["mapped"] and layer["namespace"] == namespace
        ]

    def sample_osd_pixels():
        layers = mapped("rusti-osd")
        if len(layers) != 1:
            return None
        osd = layers[0]
        if osd["w"] <= 0 or osd["h"] <= 0:
            return None
        raw = run("grim", "-o", output_name, "-")
        img = Image.open(io.BytesIO(raw)).convert("RGB")
        crop = img.crop((osd["x"], osd["y"], osd["x"] + osd["w"], osd["y"] + osd["h"]))
        fill_px = 0
        trough_px = 0
        muted_px = 0
        badge_px = 0
        for r, g, b in (crop.get_flattened_data() if hasattr(crop, "get_flattened_data") else crop.getdata()):
            if (r, g, b) == (243, 15, 201):
                badge_px += 1
            if r > 210 and g < 60 and b < 50:
                fill_px += 1
            elif b > 210 and r < 50 and g < 60:
                trough_px += 1
            elif g > 180 and b > 100 and r < 60:
                muted_px += 1
        return {"fill": fill_px, "trough": trough_px, "muted": muted_px, "badge": badge_px}

    def check_fill_ratio(expected: float, tolerance: float = 0.08):
        px = sample_osd_pixels()
        if not px:
            return False
        total = px["fill"] + px["trough"]
        if total < 80:
            return False
        ratio = px["fill"] / total
        return abs(ratio - expected) <= tolerance

    until(lambda: len(mapped("rusti-bar")) == 1, "initial bar map")

    # Bind the virtual pointer once so wl_pointer is ready before click-through testing.
    vptr = VirtualPointer(rt, display, compositor.pid, out_w, out_h)
    try:
        # 1. Rapid audio burst with direction changes, mute/unmute, and mic-mute.
        # Start: 40%, unmuted, mic unmuted.
        audio_burst = [
            "volume-up", "volume-up", "volume-up", "volume-up", "volume-up", "volume-up",  # 70%
            "volume-down", "volume-down",  # 60%
            "volume-mute",                 # 60%, muted
            "volume-up",                   # 65%, muted
            "volume-mute",                 # 65%, unmuted
            "mic-mute",                    # 65%, mic muted
            "volume-down", "volume-down",  # 55%, mic muted
        ]
        for action in audio_burst:
            ctl("osd", action)

        osd_layers = until(lambda: mapped("rusti-osd"), "rusti-osd mapped during audio burst")
        require(len(osd_layers) == 1 and osd_layers[0]["exclusive_zone"] == 0, f"bad OSD layer: {osd_layers}")

        def audio_settled(expected_vol, expected_muted, expected_mic):
            st = read_audio_state(state_path)
            return st["volume"] == expected_vol and st["muted"] == expected_muted and st["mic_muted"] == expected_mic

        until(lambda: audio_settled(55, False, True), "rapid audio burst final state (55%, unmuted, mic muted)")
        until(lambda: check_fill_ratio(0.55), "rendered OSD progress fill matches 55%")

        until(lambda: (sample_osd_pixels() or {}).get("badge", 0) > 500, "OSD icon badge")
        volume_width = mapped("rusti-osd")[0]["w"]
        # Verify muted OSD rendering before letting OSD dismiss cleanly.
        ctl("osd", "volume-mute")
        until(lambda: audio_settled(55, True, True), "volume muted state")
        until(
            lambda: (px := sample_osd_pixels()) is not None and px["muted"] > 80 and px["fill"] == 0,
            "rendered OSD shows muted trough with zero fill",
        )
        require(mapped("rusti-osd")[0]["w"] == volume_width, "mute changed OSD width")
        ctl("osd", "volume-mute")
        until(lambda: audio_settled(55, False, True), "volume unmuted state")

        # 2. Click-through verification with true Overlay stacking order:
        # Wait for rusti-osd to unmap FIRST, open control-center backdrop, then map
        # rusti-osd fresh ABOVE rusti-popup-backdrop, trigger a layout resize, and click
        # directly on the OSD center while asserting rusti-osd remains mapped during the click.
        until(lambda: not mapped("rusti-osd"), "OSD hidden before click-through stacking check")
        ctl("toggle", "control-center")
        until(lambda: len(mapped("rusti-popup-backdrop")) == 1, "control-center backdrop mapped")
        ctl("osd", "volume-up")  # 60% — maps fresh ABOVE backdrop on Layer::Overlay
        until(lambda: audio_settled(60, False, True), "volume 60% over backdrop")
        # Exercise layout changes with the shorter microphone display; mute now keeps its width.
        until(lambda: any(l["w"] == volume_width for l in mapped("rusti-osd")), "full volume OSD")
        ctl("osd", "mic-mute")
        until(lambda: audio_settled(60, False, False), "mic unmute over backdrop")
        until(lambda: any(0 < l["w"] < volume_width for l in mapped("rusti-osd")), "short mic OSD")
        ctl("osd", "mic-mute")
        until(lambda: audio_settled(60, False, True), "restore mic mute")
        ctl("osd", "volume-mute")
        until(lambda: audio_settled(60, True, True), "mute over backdrop")
        ctl("osd", "volume-mute")
        until(lambda: audio_settled(60, False, True), "unmute over backdrop")
        osd_layers = until(lambda: [l for l in mapped("rusti-osd") if l["w"] == volume_width],
                           "OSD restored above backdrop")
        osd = osd_layers[0]
        require(osd["w"] > 0 and osd["h"] > 0, f"invalid OSD bounds: {osd}")
        click_x = int(osd["x"] + osd["w"] // 2)
        click_y = int(osd["y"] + osd["h"] // 2)
        vptr.click(click_x, click_y)
        require(len(mapped("rusti-osd")) == 1, "OSD expired before click-through completed")
        until(lambda: not mapped("rusti-popup-backdrop"), "click at OSD center must pass through to backdrop")
        require(
            not json.loads(ctl("status", "--json"))["control_center_open"],
            "control-center did not close via click-through",
        )

        # 3. Rapid brightness burst with ceiling (100%), floor (1%, never 0), and direction reversal.
        # Start: 50% (raw 500/1000), brightness_step_percent = 25.
        for action in (
            "brightness-up", "brightness-up", "brightness-up",        # 75 -> 100 -> 100 (ceiling clamp)
            "brightness-down", "brightness-down", "brightness-down",  # 75 -> 50 -> 25
            "brightness-down", "brightness-down",                     # 1 -> 1 (floor clamp, never 0)
            "brightness-up",                                          # 26%
        ):
            ctl("osd", action)
        until(
            lambda: int((bl_dev / "brightness").read_text(encoding="utf-8").strip()) == 260,
            "rapid brightness final sysfs 26% after ceiling+floor clamp",
        )
        until(lambda: check_fill_ratio(0.26), "rendered OSD brightness fill matches 26%")

        # 4. Dismissal and reopening mid-exit (inside the 120 ms Leaving window), then post-hide reopen.
        until(lambda: not mapped("rusti-osd"), "OSD dismiss after brightness burst")
        ctl("osd", "volume-up")  # 65%
        until(lambda: audio_settled(65, False, True), "volume 65% settled before Leaving window")
        until(lambda: mapped("rusti-osd"), "OSD mapped post-hide")
        # Hold timeout is 600 ms from the 65% ServiceEvent; sleep 640 ms to land inside the 120 ms Leaving phase.
        time.sleep(0.64)
        ctl("osd", "volume-down")  # 60% — reopens mid-Leaving and supersedes old exit timer
        until(lambda: audio_settled(60, False, True), "reopen mid-exit settled at 60%")
        # Wait past the superseded exit timer (~720 ms from start) and verify OSD stays mapped and at 60%.
        time.sleep(0.20)
        require(len(mapped("rusti-osd")) == 1, "OSD reopened mid-exit must stay mapped past old exit timer")
        until(lambda: check_fill_ratio(0.60), "reopened OSD displays final 60% fill")
        until(lambda: not mapped("rusti-osd"), "OSD final dismissal before idle check")
    finally:
        vptr.close()

    # 5. Bar geometry intact & zero active frame callbacks after hiding (CPU < 0.2%).
    bars = mapped("rusti-bar")
    require(len(bars) == 1 and bars[0]["w"] == bars[0]["exclusive_zone"] == 36, f"bad bar geometry: {bars}")
    idle_cpu_check(daemon.pid, idle_secs)

    # 6. Clean shutdown, fixture reaping, and zero GTK/runtime diagnostics.
    ctl("quit")
    require(daemon.wait(timeout=5) == 0 and not (rt / "ctl").exists(), "unclean rustid shutdown")
    until(lambda: not audio_proc.exists(), "private pactl subscribe child not reaped")
    log_text = (work / "rustid.log").read_text(encoding="utf-8")
    require(
        not re.search(r"Gtk-WARNING|Gtk-CRITICAL|Gdk-|GLib-|panicked at", log_text),
        f"GTK or runtime diagnostic found in rustid.log:\n{log_text[-800:]}",
    )
    print("OSD rapid-input full compositor check (audio, brightness, rendered levels, click-through, reopen, idle): OK")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--fixtures-only",
        action="store_true",
        help="Verify private pactl and mock logind sysfs fixtures without starting Umbriel.",
    )
    parser.add_argument(
        "--idle-secs",
        type=int,
        default=10,
        help="Post-hide idle CPU sampling duration in seconds (default: 10).",
    )
    args = parser.parse_args()

    def interrupted(*_):
        raise SystemExit("interrupted")

    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupted)

    with tempfile.TemporaryDirectory(prefix="rusti-osd-") as name:
        work = Path(name).resolve()
        children = []
        try:
            if args.fixtures_only:
                verify_fixtures_only(work, children)
            else:
                run_full_compositor_check(work, children, max(5, args.idle_secs))
        except Exception:
            for log in sorted(work.glob("*.log")):
                print(f"--- {log.name} ---", file=sys.stderr)
                print(log.read_text(encoding="utf-8", errors="replace")[-1200:], file=sys.stderr)
            raise
        finally:
            for child in reversed(children):
                stop(child)


if __name__ == "__main__":
    main()
