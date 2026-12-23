#!/usr/bin/env python3
"""Offline contract for the opt-in greeter session. Never start a desktop."""

import configparser
import json
import os
from pathlib import Path
import select
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[1]
SESSION = ROOT / "session"
ENTRY = SESSION / "umbriel-rusti.desktop"
TOOLS = """umbriel rustid rustictl swayidle swaylock awww-daemon awww
wl-paste wl-copy cliphist grim slurp polkit-gnome-authentication-agent-1
foot nano gio glycin-thumbnailer pactl""".split()
IDLE = ["swayidle", "-w", "timeout", "600", "rusti-session-action idle-lock",
        "before-sleep", "swaylock -f", "lock", "swaylock -f"]
BINDINGS = {
    "Mod+Space": "spawn rustictl toggle launcher --mode apps",
    "Alt+Space": "spawn rustictl toggle launcher --mode apps",
    "Alt+Tab": "spawn rustictl toggle launcher --mode windows",
    "Mod+Ctrl+V": "spawn rustictl toggle launcher --mode clipboard",
    "Mod+Ctrl+W": "spawn rustictl toggle launcher --mode wallpaper",
    "Mod+Ctrl+Space": "spawn rustictl toggle launcher --mode wallpaper",
    "Mod+Shift+Space": "spawn rustictl toggle bar",
    "Mod+Shift+Ctrl+Space": "spawn rusti-session-action edit",
    "Mod+Ctrl+O": "spawn rustictl toggle control-center",
    "Mod+Ctrl+I": "spawn rustictl toggle caffeine",
    "Mod+Ctrl+L": "spawn swaylock -f",
    "Mod+Ctrl+Shift+L": "spawn rustictl toggle lid-awake",
    "Mod+Ctrl+Alt+comma": "spawn rustictl toggle dnd",
    "Mod+comma": "spawn rustictl notification invoke-latest",
    "Mod+Shift+comma": "spawn rustictl notification dismiss-latest",
    "XF86AudioRaiseVolume": "spawn rustictl osd volume-up",
    "XF86AudioLowerVolume": "spawn rustictl osd volume-down",
    "XF86AudioMute": "spawn rustictl osd volume-mute",
    "XF86AudioMicMute": "spawn rustictl osd mic-mute",
    "XF86MonBrightnessUp": "spawn rustictl osd brightness-up",
    "XF86MonBrightnessDown": "spawn rustictl osd brightness-down",
    "Mod+L": "workspace-set-layout toggle dwindle scrolling",
    "Print": "spawn rusti-session-action region",
    "Mod+Ctrl+Alt+C": "spawn rusti-session-action region",
    "Shift+Print": "spawn rusti-session-action screenshot",
    "Mod+Print": "spawn rustictl capture record-region",
    "Mod+Shift+Print": "spawn rustictl capture record-screen",
    "Mod+Alt+Space": "spawn rustictl toggle launcher --mode apps",
    "Mod+Escape": "spawn rustictl toggle control-center",
    "XF86PowerOff": "spawn rustictl toggle control-center",
    "Mod+Return": "spawn foot",
    "Mod+Q": "window-close",
    "Mod+Ctrl+Alt+Escape": "session-quit",
    **{f"Mod+{d.title()}": f"window-focus-{d}" for d in ("left", "right", "up", "down")},
    **{f"Mod+{n%10}": f"workspace-switch {n}" for n in range(1, 11)},
    **{f"Mod+Shift+{n%10}": f"window-move-to-workspace {n}" for n in range(1, 11)},
    "Mod+O": "overview-toggle",
    "Mod+F": "window-toggle-fullscreen",
    "Mod+Tab": "workspace-next",
    "Mod+Shift+Tab": "workspace-previous",
}

# No desktop binaries on the simulated login's PATH.
UTILITIES = ["jq", "timeout", "mktemp", "rm", "busctl", "flock", "python3"]
STUB = r'''#!/bin/bash
cmd=${0##*/}
printf '%s' "$cmd" >>"$LOG"
for arg in "$@"; do printf '\t%s' "$arg" >>"$LOG"; done
printf '\n' >>"$LOG"
case $cmd in
    umbriel)
        case $1 in
            config) printf '%s\n' "$VALIDATION"; exit "${VALIDATOR_RC:-0}" ;;
            -c) [[ $RUSTI_SESSION == 1 && $RUSTI_CONFIG_DIR == "$EXPECTED_DIR" &&
                   $DBUS_SESSION_BUS_ADDRESS == "unix:path=$XDG_RUNTIME_DIR/bus" ]] || exit 9
                if [[ -n $CLIENT_FIXTURE ]]; then
                    exec python3 -I -S "$CLIENT_FIXTURE" "$XDG_RUNTIME_DIR/rusti-wayland-0.sock" \
                        "$XDG_RUNTIME_DIR/wayland-0-awww-daemon.sock"
                fi ;;
            msg) if [[ -n $BLOCK_DPMS ]]; then read -r line <"$BLOCK_DPMS"; fi ;;
        esac ;;
    rustictl)
        if [[ $1 == capture && -n $CAPTURE_ERROR ]]; then printf 'error: %s\n' "$CAPTURE_ERROR" >&2; exit 1; fi
        if [[ -n $DELAY_STATUS ]]; then printf 'pending\n' >&2; read -r line || exit 8; fi
        printf '%s\n' "$STATUS"
        if [[ -n $BLOCK_STATUS ]]; then read -r line <"$BLOCK_STATUS"; fi
        exit "${STATUS_RC:-0}" ;;
    slurp) printf '%s' '7,9 80x40'; exit "${CANCEL:-0}" ;;
    grim) printf '%s' "${CAPTURE_DATA-fixture}"; exit "${CAPTURE_RC:-0}" ;;
    wl-copy) read -r -N 7 data && [[ $data == fixture ]] ;;
    swaylock|foot) exit 0 ;;
    *) exit 99 ;;
esac
'''


def system_tool(name):
    cmd = shutil.which(name, path=os.defpath)
    if not cmd:
        raise SystemExit(f"Missing offline test prerequisite: {name}")
    return cmd


class Session(unittest.TestCase):
    fixtures_only = False

    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="rusti-m4-")
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name)
        self.assertEqual(self.home.stat().st_mode & 0o777, 0o700)
        self.assertRegex(str(self.home), r"^/[A-Za-z0-9_./-]+$")  # XML and bus address
        self.bus = self.home / "bus"
        self.config = self.home / "config with spaces" / "rusti"
        self.config.mkdir(parents=True)
        self.toml = self.config / "umbriel.toml"
        self.log = self.home / "calls"
        self.bin = self.home / "bin"
        self.bin.mkdir()
        # Allow-list rather than copying the caller's display, IPC, bus or audio settings.
        self.env = {
            "PATH": str(self.bin), "HOME": str(self.home), "TMPDIR": str(self.home),
            "XDG_SEAT": "seat0", "XDG_VTNR": "2",
            "XDG_RUNTIME_DIR": str(self.home), "XDG_CONFIG_HOME": str(self.config.parent),
            "XDG_STATE_HOME": str(self.home / "state"), "XDG_CACHE_HOME": str(self.home / "cache"),
            "XDG_DATA_HOME": str(self.home / "data"), "XDG_SESSION_TYPE": "wayland",
            "DBUS_SESSION_BUS_ADDRESS": f"unix:path={self.bus}",
            "DBUS_SYSTEM_BUS_ADDRESS": f"unix:path={self.home}/no-system-bus",
            "LOG": str(self.log), "EXPECTED_DIR": str(self.config),
            "VALIDATION": '{"valid":true,"diagnostics":[]}',
        }
        for name in ("config.toml", "style.css", "theme.toml"):
            shutil.copyfile(ROOT / "config" / name, self.config / name)
        shutil.copyfile(SESSION / "umbriel.toml", self.toml)
        for name in ("rusti-session", "rusti-session-action"):
            shutil.copy(SESSION / name, self.bin / name)
        for name in TOOLS:
            cmd = self.bin / name
            cmd.write_text(STUB)
            cmd.chmod(0o700)
        for name in UTILITIES:
            (self.bin / name).symlink_to(system_tool(name))

    def start_bus(self):
        # No includes, service directories or systemd activation. Only our private socket.
        address = f"unix:path={self.bus}"
        config = self.home / "bus.conf"
        config.write_text(f'''<busconfig><type>session</type><listen>{address}</listen>
            <auth>EXTERNAL</auth><policy context="default">
            <allow send_destination="org.freedesktop.DBus"/>
            <allow receive_sender="org.freedesktop.DBus"/></policy></busconfig>''')
        daemon = subprocess.Popen([system_tool("dbus-daemon"), "--nofork", "--print-address=1",
                                   f"--config-file={config}"], cwd=self.home, env=self.env,
                                  stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True)
        output = daemon.stdout
        assert output is not None

        def stop_bus():
            daemon.terminate()
            try:
                daemon.wait(timeout=2)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait()
            output.close()

        self.addCleanup(stop_bus)
        self.assertTrue(select.select([output], [], [], 3)[0], "Private bus not ready")
        self.assertEqual(output.readline().strip().split(",")[0], address)
        self.assertTrue(self.bus.is_socket())

    def run_in_fixture(self, *args, **env):
        return subprocess.run(args, cwd=self.home, env=self.env | env, text=True,
                              stdin=subprocess.DEVNULL, capture_output=True, timeout=5)

    def simulate(self, *actions, ok=True, **env):
        self.log.write_text("")
        if actions:
            argv = ["rusti-session-action", *actions]
            env = {"RUSTI_SESSION": "1", "WAYLAND_DISPLAY": "wayland-test",
                   "RUSTI_CONFIG_DIR": str(self.config)} | env
        else:
            argv = ["rusti-session"]
        result = self.run_in_fixture(*argv, **env)
        calls = [line.split("\t") for line in self.log.read_text().splitlines()]
        self.assertEqual(result.returncode == 0, ok, (argv, calls, result.stderr))
        return calls

    def test_desktop_and_scripts(self):
        entry = configparser.ConfigParser(interpolation=None)
        entry.optionxform = lambda optionstr: optionstr
        entry.read(ENTRY)
        self.assertEqual(entry.sections(), ["Desktop Entry"])
        self.assertEqual(dict(entry["Desktop Entry"]), {
            "Name": "Umbriel (rusti)", "Type": "Application", "Exec": "rusti-session",
            "TryExec": "rusti-session",
        })
        validator = shutil.which("desktop-file-validate", path=os.defpath)
        if validator:
            result = self.run_in_fixture(validator, ENTRY)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for name in ("rusti-session", "rusti-session-action"):
            self.assertTrue(os.access(SESSION / name, os.X_OK))
            result = self.run_in_fixture("/bin/bash", "-n", SESSION / name)
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_standalone_config(self):
        cfg = tomllib.loads(self.toml.read_text())
        self.assertEqual(set(cfg), {"include", "general", "layout", "appearance", "layer_rule", "events", "keybinds", "input"})
        self.assertEqual(cfg["include"], {"optional": {"files": ["umbriel-colors.toml"]}})
        self.assertEqual(cfg["events"], {"lid_close": "rusti-session-action lid-close",
                                         "lid_open": "rusti-session-action lid-open"})
        self.assertEqual([shlex.split(cmd) for cmd in cfg["general"]["autostart"]], [
            ["rustid"], IDLE, ["awww-daemon"], ["polkit-gnome-authentication-agent-1"],
            ["wl-paste", "--type", "text", "--watch", "cliphist", "store"],
            ["wl-paste", "--type", "image", "--watch", "cliphist", "store"],
        ])
        self.assertEqual(cfg["layout"]["mode"], "scrolling")
        self.assertTrue(cfg["appearance"]["blur"]["enabled"])
        self.assertEqual(cfg["layer_rule"], [
            {"match": {"namespace": "^rusti-bar$"}, "blur": True, "blur_optimized": True},
            {"match": {"namespace": "^rusti-(popup|launcher|osd|notification)$"},
             "blur": True, "blur_optimized": False},
            {"match": {"namespace": "^rusti-popup-backdrop$"}, "blur": False},
        ])
        repeats = {"XF86AudioRaiseVolume", "XF86AudioLowerVolume", "XF86MonBrightnessUp", "XF86MonBrightnessDown"}
        self.assertEqual(cfg["input"]["keyboard"]["layout"], "de")
        for key, cmd in BINDINGS.items():
            with self.subTest(key=key):
                self.assertEqual(cfg["keybinds"][key], {"action": cmd, "repeat": key in repeats})
        for key, entry in cfg["keybinds"].items():
            if entry["action"].startswith("spawn "):
                self.assertIn(key, BINDINGS)

    def test_offline_validator(self):
        if self.fixtures_only:
            self.skipTest("--fixtures-only: real Umbriel config validator requires a local installation")
        # The only real Umbriel invocation. The private copy has no user includes.
        result = self.run_in_fixture(system_tool("umbriel"),
                                     "config", "validate", "--json", "-c", self.toml)
        self.assertEqual(result.returncode, 0, (result.stderr, result.stdout))
        report = json.loads(result.stdout)
        self.assertIs(report["valid"], True)
        self.assertEqual(report["diagnostics"], [])
        print("umbriel config validate --json -c <private copy>: valid=true, diagnostics=[]")

    def test_login_validates_then_execs_only_the_standalone_config(self):
        self.start_bus()
        expected = [
            ["umbriel", "config", "validate", "--json", "-c", str(self.toml)],
            ["umbriel", "-c", str(self.toml)],
        ]
        self.assertEqual(self.simulate(), expected)
        del self.env["DBUS_SESSION_BUS_ADDRESS"]
        self.assertEqual(self.simulate(), expected)

    def test_logout_removes_abandoned_sockets_before_relogin(self):
        self.start_bus()
        names = ("rusti-wayland-0.sock", "wayland-0-awww-daemon.sock")
        fixture = self.home / "clients.py"
        fixture.write_text("""import socket, sys
for name in sys.argv[1:]:
    with socket.socket(socket.AF_UNIX) as sock:
        sock.bind(name)
        sock.listen()
""")
        for _ in range(2):
            calls = self.simulate(CLIENT_FIXTURE=str(fixture))
            self.assertEqual(calls[-1], ["umbriel", "-c", str(self.toml)])
            self.assertEqual([n for n in names if os.path.lexists(self.home / n)], [])

    def test_logout_preserves_bound_sockets_and_forwards_termination(self):
        self.start_bus()
        fixture = self.home / "wait.py"
        fixture.write_text("""import signal
def exit_fixture(*_):
    raise SystemExit(17)
signal.signal(signal.SIGTERM, exit_fixture)
signal.alarm(6)
print("ready", flush=True)
signal.pause()
""")
        env = self.env | {"CLIENT_FIXTURE": str(fixture)}
        with socket.socket(socket.AF_UNIX) as live, socket.socket(socket.AF_UNIX) as bound:
            with subprocess.Popen(["rusti-session"], cwd=self.home, env=env,
                                  stdout=subprocess.PIPE, start_new_session=True) as login:
                try:
                    assert login.stdout is not None
                    self.assertTrue(select.select([login.stdout], [], [], 3)[0])
                    self.assertEqual(login.stdout.readline(), b"ready\n")
                    # No markers yet: a simultaneous second launch must still be refused.
                    self.assertIn("Another Rusti session", self.run_in_fixture("rusti-session").stderr)
                    a = self.home / "rusti-wayland-0.sock"
                    b = self.home / "wayland-0-awww-daemon.sock"
                    live.bind(str(a))
                    live.listen()
                    bound.bind(str(b))
                    login.terminate()
                    self.assertEqual(login.wait(timeout=4), 17)
                    self.assertTrue(a.is_socket() and b.is_socket())
                    self.assertFalse(select.select([live], [], [], 0)[0])
                finally:
                    if login.poll() is None:
                        os.killpg(login.pid, signal.SIGKILL)

    def test_logout_ignores_files_symlinks_and_other_sockets(self):
        self.start_bus()
        fixture = self.home / "other.py"
        fixture.write_text("""import os, socket, sys
with socket.socket(socket.AF_UNIX) as sock:
    sock.bind("rusti-wayland-1.sock")
os.symlink("rusti-wayland-1.sock", sys.argv[1])
open(sys.argv[2], "x").close()
""")
        self.simulate(CLIENT_FIXTURE=str(fixture))
        self.assertTrue((self.home / "rusti-wayland-0.sock").is_symlink())
        self.assertTrue((self.home / "wayland-0-awww-daemon.sock").is_file())
        self.assertTrue((self.home / "rusti-wayland-1.sock").is_socket())

    def test_missing_stale_and_unresponsive_bus(self):
        with self.subTest(case="nonexistent"):
            self.assertEqual(self.simulate(ok=False), [])
        with socket.socket(socket.AF_UNIX) as silent:
            silent.bind(str(self.bus))
            silent.listen()
            with self.subTest(case="socket without D-Bus handshake"):
                self.assertEqual(self.simulate(ok=False), [])
        self.assertTrue(self.bus.is_socket())
        with self.subTest(case="disconnected socket"):
            self.assertEqual(self.simulate(ok=False), [])

    def test_rejects_foreign_address_and_link_to_a_responsive_bus(self):
        self.start_bus()
        other = self.home / "other"
        other.mkdir(mode=0o700)
        (other / "bus").symlink_to(self.bus)
        alias = f"unix:path={other}/bus"
        for override in (alias, f"unix:path={self.bus};{alias}", f"unix:path={self.home}/missing"):
            with self.subTest(override=override):
                self.assertEqual(self.simulate(ok=False, DBUS_SESSION_BUS_ADDRESS=override), [])
        self.assertEqual(self.simulate(ok=False, XDG_RUNTIME_DIR=str(other),
                                       DBUS_SESSION_BUS_ADDRESS=alias), [])

    def test_local_seat_is_mandatory_even_without_ssh_environment(self):
        self.start_bus()
        for env in ({"XDG_SEAT": ""}, {"XDG_VTNR": "0"}, {"XDG_VTNR": ""},
                    {"XDG_SESSION_REMOTE": "1"}, {"SSH_CLIENT": "fixture"}):
            with self.subTest(env=env):
                self.assertEqual(self.simulate(ok=False, **env), [])

    def test_no_nested_or_remote_login(self):
        self.start_bus()
        for key in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "UMBRIEL_SOCKET",
                    "RUSTI_CONTROL_SOCKET", "SWAYSOCK", "HYPRLAND_INSTANCE_SIGNATURE",
                    "SSH_CONNECTION", "RUSTI_SESSION"):
            with self.subTest(key=key):
                self.assertEqual(self.simulate(ok=False, **{key: "fixture"}), [])
        for name in ("wayland-0", "umbriel-wayland-1.sock", "rusti-wayland-2.sock"):
            marker = self.home / name
            marker.touch()
            self.assertEqual(self.simulate(ok=False), [])
            marker.unlink()

    def test_missing_prerequisites_never_reach_umbriel(self):
        self.start_bus()
        for name in TOOLS + ["rusti-session-action"] + UTILITIES:
            with self.subTest(name=name):
                tool = self.bin / name
                saved = tool.rename(self.bin / "hidden")
                self.assertEqual(self.simulate(ok=False), [])
                saved.rename(tool)
        for name in ("config.toml", "theme.toml", "style.css", "umbriel.toml"):
            file = self.config / name
            saved = file.rename(self.config / "hidden")
            self.assertEqual(self.simulate(ok=False), [])
            saved.rename(file)
        for key in ("XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"):
            self.assertEqual(self.simulate(ok=False, **{key: ""}), [])
        self.assertEqual(self.simulate(ok=False, XDG_CONFIG_HOME="relative"), [])

    def test_non_executable_locker_blocks_login(self):
        self.start_bus()
        (self.bin / "swaylock").chmod(0o600)
        self.assertEqual(self.simulate(ok=False), [])

    def test_invalid_or_diagnostic_config_never_starts(self):
        self.start_bus()
        for case in ({"VALIDATION": '{"valid":false,"diagnostics":[]}'},
                     {"VALIDATION": '{"valid":true,"diagnostics":["warning"]}'},
                     {"VALIDATION": "broken"}, {"VALIDATOR_RC": "1"}):
            self.assertEqual(self.simulate(ok=False, **case), [
                ["umbriel", "config", "validate", "--json", "-c", str(self.toml)]])

    def test_caffeine_only_suppresses_idle_when_confirmed(self):
        status = ["rustictl", "status", "--json"]
        active = '{"caffeine_active":true,"lid_awake_active":false}'
        self.assertEqual(self.simulate("idle-lock", STATUS=active), [status])
        for case in ({"STATUS": '{"caffeine_active":false,"lid_awake_active":true}'},
                     {"STATUS": '{"caffeine_active":"true"}'}, {"STATUS": "{}"},
                     {"STATUS": "?"}, {"STATUS": active, "STATUS_RC": "1"}):
            self.assertEqual(self.simulate("idle-lock", **case), [status, ["swaylock", "-f"]])

    def test_lid_awake_targets_only_the_panel_and_open_always_restores(self):
        status = ["rustictl", "status", "--json"]
        self.assertEqual(self.simulate("lid-close", STATUS='{"lid_awake_active":true}'),
                         [status, ["umbriel", "msg", "dpms-off", "eDP-1"]])
        for value in ('{"lid_awake_active":false,"caffeine_active":true}', "?"):
            self.assertEqual(self.simulate("lid-close", STATUS=value), [status])
        self.assertEqual(self.simulate("lid-open"), [["umbriel", "msg", "dpms-on", "eDP-1"]])

    def test_lid_open_during_pending_close_restores_last(self):
        # Signal entry to the real lock instead of hoping two timed sleeps overlap.
        lock = self.bin / "flock"
        lock.rename(self.bin / "real-flock")
        lock.write_text('#!/bin/bash\nif [[ $NOTIFY ]]; then printf "waiting\\n" >&2; fi\n'
                        'exec real-flock "$@"\n')
        lock.chmod(0o700)
        env = self.env | {"RUSTI_SESSION": "1", "WAYLAND_DISPLAY": "wayland-test"}
        with subprocess.Popen(["rusti-session-action", "lid-close"], cwd=self.home,
                              env=env | {"DELAY_STATUS": "1", "STATUS": '{"lid_awake_active":true}'},
                              stdin=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as close:
            assert close.stderr is not None
            self.assertTrue(select.select([close.stderr], [], [], 2)[0])
            self.assertEqual(close.stderr.readline(), "pending\n")
            with subprocess.Popen(["rusti-session-action", "lid-open"], cwd=self.home,
                                  env=env | {"NOTIFY": "1"}, stdin=subprocess.DEVNULL,
                                  stderr=subprocess.PIPE, text=True) as opened:
                # Ready on lock attempt, or EOF if an unguarded open already finished.
                assert opened.stderr is not None
                self.assertTrue(select.select([opened.stderr], [], [], 2)[0])
                close.communicate("continue\n", timeout=3)
                self.assertEqual(close.returncode, 0)
                self.assertEqual(opened.wait(timeout=3), 0)
        self.assertEqual(self.log.read_text().splitlines(), [
            "rustictl\tstatus\t--json", "umbriel\tmsg\tdpms-off\teDP-1", "umbriel\tmsg\tdpms-on\teDP-1"])

    def test_hanging_commands_are_bounded(self):
        fifo = str(self.home / "block")
        os.mkfifo(fifo)
        status = {"STATUS": '{"caffeine_active":true,"lid_awake_active":true}', "BLOCK_STATUS": fifo}
        query = ["rustictl", "status", "--json"]
        self.assertEqual(self.simulate("idle-lock", **status), [query, ["swaylock", "-f"]])
        self.assertEqual(self.simulate("lid-close", **status), [query])
        self.assertEqual(self.simulate("lid-open", BLOCK_DPMS=fifo, ok=False),
                         [["umbriel", "msg", "dpms-on", "eDP-1"]])

    def test_session_actions_and_cancelled_selection(self):
        self.assertEqual(self.simulate("edit"), [["foot", "-e", "nano", str(self.config / "config.toml")]])
        # A running shell takes over completely; a failing or hanging one must not break the keys.
        status = ["rustictl", "status", "--json"]
        self.assertEqual(self.simulate("screenshot"), [status, ["rustictl", "capture", "screen"]])
        self.assertEqual(self.simulate("region"), [status, ["rustictl", "capture", "region"]])
        for error in ("a capture is already in progress", "no active display to record",
                      "invalid control request: missing field `action`"):
            self.assertEqual(self.simulate("region", CAPTURE_ERROR=error, ok=False),
                             [status, ["rustictl", "capture", "region"]])
        old = {"CAPTURE_ERROR": "invalid control request: unknown variant `capture`, expected one of `toggle-bar`"}
        self.assertEqual(self.simulate("region", **old), [
            status, ["rustictl", "capture", "region"], ["slurp"], ["grim", "-g", "7,9 80x40", "-"],
            ["wl-copy", "--type", "image/png"]])
        self.assertEqual(self.simulate("screenshot", **old), [
            status, ["rustictl", "capture", "screen"], ["grim", "-"], ["wl-copy", "--type", "image/png"]])
        fifo = str(self.home / "block-shot")
        os.mkfifo(fifo)
        copy = ["wl-copy", "--type", "image/png"]
        self.assertEqual(self.simulate("screenshot", BLOCK_STATUS=fifo), [status, ["grim", "-"], copy])
        gone = {"STATUS_RC": "1"}
        self.assertEqual(self.simulate("screenshot", **gone), [status, ["grim", "-"], copy])
        self.assertEqual(self.simulate("region", **gone),
                         [status, ["slurp"], ["grim", "-g", "7,9 80x40", "-"], copy])
        self.assertEqual(self.simulate("region", CANCEL="1", **gone), [status, ["slurp"]])
        self.assertEqual(self.simulate("screenshot", CAPTURE_RC="1", ok=False, **gone), [status, ["grim", "-"]])
        self.assertEqual(self.simulate("screenshot", CAPTURE_DATA="", ok=False, **gone), [status, ["grim", "-"]])
        self.assertFalse(list(self.home.glob("rusti-shot.*")))
        self.assertEqual(self.simulate("idle-lock", RUSTI_SESSION="", ok=False), [])
        self.assertEqual(self.simulate("lid-open", WAYLAND_DISPLAY="", ok=False), [])

    def test_guard_rejects_x11_extra_args_and_unknown_action(self):
        self.start_bus()
        # Refuses X11 sessions even on a local seat with a valid user bus.
        self.log.write_text("")
        x11 = self.run_in_fixture("rusti-session", XDG_SESSION_TYPE="x11")
        self.assertEqual(x11.returncode, 1)
        self.assertIn("Refusing an X11 login.", x11.stderr)
        self.assertEqual(self.log.read_text(), "")
        # Refuses unexpected CLI arguments to rusti-session.
        self.log.write_text("")
        extra = self.run_in_fixture("rusti-session", "--unexpected")
        self.assertEqual(extra.returncode, 1)
        self.assertIn("No arguments expected", extra.stderr)
        self.assertEqual(self.log.read_text(), "")
        # Unknown action subcommands exit with usage error code 2 without invoking helpers.
        self.log.write_text("")
        unknown = self.run_in_fixture(
            "rusti-session-action", "unknown-action",
            RUSTI_SESSION="1", WAYLAND_DISPLAY="wayland-test",
            RUSTI_CONFIG_DIR=str(self.config),
        )
        self.assertEqual(unknown.returncode, 2)
        self.assertEqual(unknown.stderr, "")
        self.assertEqual(self.log.read_text(), "")
        for args in ((), ("lid-open", "extra")):
            with self.subTest(args=args):
                wrong_count = self.run_in_fixture(
                    "rusti-session-action", *args,
                    RUSTI_SESSION="1", WAYLAND_DISPLAY="wayland-test",
                    RUSTI_CONFIG_DIR=str(self.config),
                )
                self.assertEqual(wrong_count.returncode, 1, wrong_count.stderr)
                self.assertEqual(self.log.read_text(), "")


if __name__ == "__main__":
    if not (SESSION / "umbriel.toml").is_file():
        raise SystemExit("FAIL: missing session/umbriel.toml")
    if "--fixtures-only" in sys.argv:
        sys.argv.remove("--fixtures-only")
        Session.fixtures_only = True
    unittest.main(verbosity=2)
