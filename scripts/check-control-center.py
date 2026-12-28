#!/usr/bin/env python3
"""Exercise real GTK Control Center navigation on a private 1080p Umbriel output."""
from contextlib import ExitStack, contextmanager
import io
import json
import os
from pathlib import Path
import re
import runpy
import signal
import socket
import struct
import subprocess as sp
import tempfile
import tomllib
import time

from PIL import Image, ImageChops

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/release"
blur = runpy.run_path(str(ROOT / "scripts/check-popup-blur.py"))
require, until, stop = (blur[key] for key in ("require", "until", "stop"))
SIZE = (1920, 1080)
PAGES = ("audio", "power", "settings", "session", "customize")
DEVICES = ("displays", "history", "monitor")
LINKS = [f"{name}-link" for name in (*PAGES, *DEVICES)]
DETAILS = [f"{name}-page" for name in (*PAGES, *DEVICES)]
# Backgrounds only: preserve the default theme's sizing and hit targets.
EDITS = ["reload-draft", "tile-down-0", "tile-remove-0", "reset-panel", "project-colors", "width-up", "icon_size-up", "apply", "profile-mist", "profile-custom", "profile-wallpaper",
         "widgets", "desktop-clock", "bar-tasks"]
SESSION = ["logout", "restart", "duration-15"]
MARKERS = [*EDITS, *SESSION, "dnd", "caffeine", "lid-awake", "timed", "awake-status", "lid-status", "desk", "confirm-banner", "app-group", "read-all", "dismiss-group", "conflict", "overview", "session", "back", "slider", "toggle", "media-title", "heading", *LINKS, *DETAILS]
COLORS = {name: (235, (13 + 15 * i) % 256, (107 + 67 * i) % 256) for i, name in enumerate(MARKERS)}

# Real BlueZ is unavailable on the private bus. Supply one read-only adapter
# so the Bluetooth tile takes part in the width and height measurements.
BLUEZ = """
from gi.repository import Gio, GLib
from pathlib import Path
bus = Gio.bus_get_sync(Gio.BusType.SYSTEM)
info = Gio.DBusNodeInfo.new_for_xml('<node><interface name="org.freedesktop.DBus.ObjectManager">'
    '<method name="GetManagedObjects"><arg type="a{oa{sa{sv}}}" direction="out"/></method></interface></node>')
objects = {"/org/bluez/hci0": {"org.bluez.Adapter1": {"Powered": GLib.Variant("b", True)}}}
def get_objects(*args):
    args[-1].return_value(GLib.Variant("(a{oa{sa{sv}}})", (objects,)))
bus.register_object("/", info.interfaces[0], get_objects, None, None)
Gio.bus_own_name_on_connection(bus, "org.bluez", Gio.BusNameOwnerFlags.NONE,
                               lambda *_: Path("adapter").touch(), None)
GLib.MainLoop().run()
"""


# Issue disposable locks on the test bus only. The real system must never
# receive requests from this fixture.
LOGIND = """
import dbus, dbus.service, os
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib
from pathlib import Path
assert os.environ["DBUS_SYSTEM_BUS_ADDRESS"] == os.environ["DBUS_SESSION_BUS_ADDRESS"] == f"unix:path={Path.cwd() / 'rt' / 'bus'}"
DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
name = dbus.service.BusName("org.freedesktop.login1", bus=bus, do_not_queue=True)
class Session(dbus.service.Object):
    @dbus.service.method("org.freedesktop.DBus.Properties", in_signature="s", out_signature="a{sv}")
    def GetAll(self, interface):
        assert interface == "org.freedesktop.login1.Session"
        return {"Active": dbus.Boolean(True), "LockedHint": dbus.Boolean(False)}
session = Session(bus, "/org/freedesktop/login1/session/test")
class Manager(dbus.service.Object):
    @dbus.service.method("org.freedesktop.login1.Manager", in_signature="s", out_signature="o")
    def GetSession(self, session_id):
        return session.__dbus_object_path__

    @dbus.service.method("org.freedesktop.login1.Manager", in_signature="ssss", out_signature="h")
    def Inhibit(self, what, who, why, mode):
        assert what in ("idle", "handle-lid-switch:sleep") and mode == "block"
        read, write = os.pipe()
        fd = dbus.types.UnixFd(write)
        os.close(write)
        def released(*args):
            os.close(read)
            print("released", what, flush=True)
            return False
        GLib.io_add_watch(read, GLib.IO_HUP, released)
        print("held", what, flush=True)
        return fd
manager = Manager(bus, "/org/freedesktop/login1")
Path("login-ready").touch()
GLib.MainLoop().run()
"""

# Started only after the other UI checks. Both names live on the isolated test bus.
BATTERY = r"""
from gi.repository import Gio, GLib
from pathlib import Path
import os
address = os.environ["DBUS_SYSTEM_BUS_ADDRESS"]
assert address == f"unix:path={Path.cwd() / 'rt' / 'bus'}"
flags = Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION
bus = Gio.DBusConnection.new_for_address_sync(address, flags, None, None)
root = '/org/freedesktop/UPower'
service = 'org.freedesktop.UPower'
v = GLib.Variant

def register(suffix, interface, props):
    def get(conn, sender, path, iface, name):
        return props[name]
    def set_profile(conn, sender, path, iface, name, value):
        if name != 'ActiveProfile':
            return False
        props[name] = value
        with Path('profile.log').open('a') as log:
            print(value.unpack(), file=log)
        bus.emit_signal(None, path, 'org.freedesktop.DBus.Properties', 'PropertiesChanged',
                        v('(sa{sv}as)', (iface, {name: value}, [])))
        return True
    xml = f'<node><interface name="{service}{interface}">'
    for key, value in props.items():
        access = 'readwrite' if key == 'ActiveProfile' else 'read'
        xml += f'<property name="{key}" type="{value.get_type_string()}" access="{access}"/>'
    info = Gio.DBusNodeInfo.new_for_xml(xml + '</interface></node>')
    bus.register_object(root + suffix, info.interfaces[0], None, get, set_profile)

register('', '', {'OnBattery': v('b', True)})
register('/devices/DisplayDevice', '.Device', {'IsPresent': v('b', True), 'Percentage': v('d', 15.0), 'State': v('u', 2)})
register('/PowerProfiles', '.PowerProfiles', {
    'ActiveProfile': v('s', 'balanced'),
    'Profiles': v('aa{sv}', [{'Profile': v('s', p)} for p in ('balanced', 'power-saver')])})
for name in [service + '.PowerProfiles', service]:
    Gio.bus_own_name_on_connection(bus, name, Gio.BusNameOwnerFlags.NONE, None, None)
GLib.MainLoop().run()
"""


PRIVACY = {"mic": (248, 115, 7), "camera": (35, 229, 141), "screen": (175, 118, 252)}


def style():
    css = (ROOT / "config/style.css").read_text()
    for name, color in PRIVACY.items():
        css += f"\n.rusti-bar .privacy-{name} {{ background: rgb{color}; }}"
    for name, color in COLORS.items():
        kind = "button" if name in [*EDITS, *LINKS, *SESSION, "back", "read-all", "dismiss-group"] else ""
        selector = f".rusti-control-center {kind}.cc-{name}.cc-{name}"
        if name in ("apply", "reload-draft", "reset-panel", "project-colors", "widgets", "desktop-clock", "bar-tasks"):
            # Outrank Customize's checked and sensitive state without changing the layout.
            selector += f".cc-{name}.cc-{name}"
        if name in ("dnd", "caffeine", "lid-awake", "power-link"):
            selector = f".rusti-control-center button.cc-{name}.cc-{name}"
            css += f"\n{selector}:hover {{ box-shadow: inset 0 0 0 3px #2cfa8c; }}"
            selector += " .cc-tile-content" if name == "power-link" else " .cc-toggle-title"
        if name == "timed":
            selector = ".rusti-control-center button.cc-dnd .cc-toggle-sub"
        if name == "awake-status":
            selector = ".rusti-control-center button.cc-caffeine .cc-toggle-sub"
        if name == "lid-status":
            selector = ".rusti-control-center button.cc-lid-awake .cc-toggle-sub"
        if name == "toggle":
            # Outrank the active radio's transparent background, including on hover.
            selector = ".rusti-control-center .cc-overview .cc-section button.cc-toggle.cc-toggle"
        css += f"\n{selector} {{ background: rgb{color}; transition: none; }}"
        if kind:
            css += f"\n{selector}:hover {{ box-shadow: inset 0 0 0 3px #2cfa8c; }}"
    css += """
.rusti-bar button.clock-btn.clock-btn { background: #d3416d; transition: none; }
.rusti-calendar .reminder-form entry.reminder-title { background: #754dbe; }
.rusti-calendar .icloud-row { background: #b94a36; }
.icloud-next { background: #9474bb; }
.rusti-calendar button.icloud-filter { background: #ea7b8d; transition:none; }
.rusti-calendar checkbutton.icloud-choice:first-child { background: #12a699; transition:none; }
.rusti-calendar button.icloud-refresh { background: #d34abe; transition:none; }
.rusti-calendar .icloud-failed { background: #e88351; }
.rusti-calendar button.icloud-refresh:hover,
.rusti-calendar button.icloud-filter:hover,
.rusti-calendar checkbutton.icloud-choice:first-child:hover { box-shadow: inset 0 0 0 3px #2cfa8c; }
.rusti-calendar button.reminder-remove { background: #ca436a; }
.rusti-calendar calendar header button:last-child { background: #37caa5; }
.rusti-calendar calendar label:selected { outline: 1px solid #fe6132; }
.rusti-calendar calendar header button:last-child:hover,
.rusti-calendar .reminder-form entry.reminder-title:hover,
.rusti-calendar button.reminder-remove:hover { box-shadow: inset 0 0 0 3px #2cfa8c; }
.rusti-control-center .cc-settings-page switch:checked { outline: 2px solid #fe6132; }
.rusti-bar button.custom-widget.widget-updates.state-new { background: #2256e6; transition: none; }
.rusti-widget-dashboard button.wd-refresh.wd-refresh { background: #593bea; transition: none; }
.rusti-widget-dashboard button.wd-refresh.wd-refresh:disabled { background: #58e3c3; opacity: 1; }
.rusti-widget-dashboard button.wd-refresh.wd-refresh:hover { box-shadow: inset 0 0 0 3px #2cfa8c; }
.rusti-widget-dashboard button.wd-update.wd-update { background: #ee4a82; transition: none; }
.rusti-widget-dashboard button.wd-update.wd-update:hover { box-shadow: inset 0 0 0 3px #2cfa8c; }
"""
    # On the session page, check the last few pixels of the button row.
    return css + "\n.rusti-control-center .cc-session { box-shadow: inset 0 -4px #14ed73; }\n"


def mask(image, color):
    diff = ImageChops.difference(image, Image.new("RGB", image.size, color))
    return diff.convert("L", (1, 1, 1, 0)).point([255] + [0] * 255)


def bands(projection):
    return [match.span() for match in re.finditer(b"\x01{4,}", bytes(projection))]


def marker_box(image, color):
    # A single antialiased pixel can match the test color after a theme switch.
    # Require contiguous spans before using a region as a click target.
    xs, ys = map(bands, mask(image, color).getprojection())
    if xs and ys:
        return xs[0][0], ys[0][0], xs[-1][1], ys[-1][1]


def click(pointer, frame, x, y, button=272):
    # Confirm GTK itself hit a navigation button before sending a press.
    pointer._wire(5, 1, pointer._args(pointer._now(), x, y, *SIZE))
    pointer._wire(5, 4)

    def hovering():
        image, _, left, top = frame()
        box = mask(image, (44, 250, 140)).getbbox()
        return box and box[0] < x - left < box[2] and box[1] < y - top < box[3]

    until(hovering, "navigation hover; refusing to click", seconds=2)
    pointer.click(x, y, button)


def peer(path, child, sandbox=False):
    require(path.is_socket() and path.stat().st_uid == os.getuid(), "missing private socket")
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(2)
        sock.connect(str(path))
        pid, uid, _ = struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
    require(uid == os.getuid() and child.poll() is None, "unexpected socket owner")
    if sandbox:
        # bwrap --as-pid-1 runs rustid as its direct child, not as the wrapper PID.
        proc = Path("/proc") / str(pid)
        require((proc / "exe").samefile(BIN / "rustid") and
                f"PPid:\t{child.pid}" in (proc / "status").read_text().splitlines(), "unexpected rustid peer")
    else:
        require(pid == child.pid, "unexpected fixture peer")
    return pid


@contextmanager
def keyboard(work, env, compositor, run):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(3)
        sock.connect(str(work / "rt" / env["WAYLAND_DISPLAY"]))
        creds = struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
        require(creds[:2] == (compositor.pid, os.getuid()), "not the private compositor")

        def args(*vals):
            return struct.pack("I" * len(vals), *vals)

        def wire(obj, op, payload):
            sock.sendall(args(obj, op | ((8 + len(payload)) << 16)) + payload)

        wire(1, 1, args(2))
        wire(1, 0, args(3))
        manager = seat = None
        while True:
            obj, opcode, data = blur["read_wl_event"](sock)
            if obj == 3:
                break
            if obj == 2 and opcode == 0:
                if data[8:].startswith(b"zwp_virtual_keyboard_manager_v1\0"):
                    manager = data[:-4] + args(1, 4)
                if data[8:].startswith(b"wl_seat\0"):
                    seat = data[:-4] + args(1, 5)
        require(manager and seat, "no private virtual keyboard")
        wire(2, 0, manager)
        wire(2, 0, seat)
        wire(4, 0, args(5, 6))
        keymap = run("/usr/bin/xkbcli", "compile-keymap", "--layout", "us") + b"\0"
        with os.fdopen(os.memfd_create("test-keymap"), "wb") as fd:
            fd.write(keymap)
            fd.seek(0)
            sock.sendmsg([args(6, 16 << 16, 1, len(keymap))],
                         [(socket.SOL_SOCKET, socket.SCM_RIGHTS, args(fd.fileno()))])
        time.sleep(.2)

        def key(code, ctrl=False, shift=False, alt=False, *, hold=.05, super_key=False):
            wire(6, 2, args(4 * ctrl | shift | 8 * alt | 64 * super_key, 0, 0, 0))
            for down in (1, 0):
                wire(6, 1, args(int(time.monotonic() * 1000) & 0xffffffff, code, down))
                time.sleep(hold if down else .05)
            wire(6, 2, args(0, 0, 0, 0))

        yield key


def check_clipboard(work, env, compositor, run):
    # The fixture has a fresh HOME/cache, no inherited clipboard and a fake wl-copy.
    require(env["XDG_CACHE_HOME"] == str(work / "cache") and env["HOME"] == str(work / "home"),
            "not a private cliphist")
    copied = work / "home/copied"
    pins = work / "state/rusti/clipboard-pins.json"
    color = (241, 15, 113)
    buf = io.BytesIO()
    Image.new("RGB", (320, 180), color).save(buf, format="PNG")
    image, marker = buf.getvalue(), b"PrivateClipboardMarker"

    def history(action, data):
        sp.run(["/usr/bin/cliphist", action], input=data, cwd=work, env=env, check=True, timeout=5)

    def visible():
        raw = run("/usr/bin/grim", "-t", "ppm", "-o", "HEADLESS-1", "-")
        return mask(Image.open(io.BytesIO(raw)), color).histogram()[255] > 1000

    def opened():
        return any(l["namespace"] == "rusti-launcher" and l["mapped"]
                   for l in json.loads(run("/usr/bin/umbriel", "layers", "--json")))

    def launch():
        run(BIN / "rustictl", "toggle", "launcher", "--mode", "clipboard")
        until(opened, "clipboard launcher")
        until(visible, "selected clipboard image")

    history("store", marker)
    history("store", image)
    launch()
    with keyboard(work, env, compositor, run) as key:
        key(33, True)  # Ctrl+F
        until(lambda: pins.exists() and json.loads(pins.read_bytes())[1], "image pin")
        require(pins.stat().st_mode & 0o777 == 0o600, "pin permissions")
        until(visible, "pin refresh")
        key(1)
        until(lambda: not opened(), "escape")
        history("store", b"extra entry")
        history("store", image)  # cliphist assigns a fresh ID
        history("store", marker)
        launch()  # pinned image before newer text
        key(31, True)  # Ctrl+S
        key(108)  # Down must not select unpinned text
        until(visible, "pinned filter")
        key(28)
        until(lambda: not opened(), "copy and exit")
        require(copied.read_bytes() == image, "image copy mismatch")
        launch()
        key(33, True)
        until(lambda: not json.loads(pins.read_bytes())[1], "unpin")
        until(visible, "unpin selection")
        key(103)  # Up to text
        until(lambda: not visible(), "cleared image")
        key(33, True)
        until(lambda: json.loads(pins.read_bytes())[1], "text pin")
        require(marker not in pins.read_bytes() + run(BIN / "rustictl", "status", "--json"), "clip leak")
        # Do not let an empty, still-loading list satisfy the stale-entry test.
        def select_image():
            key(108)
            time.sleep(.35)
            return visible()

        until(select_image, "select image after pinning text")
        copied.unlink()
        line = next(row for row in run("/usr/bin/cliphist", "list").splitlines() if b" png " in row)
        history("delete", line + b"\n")
        require(line not in run("/usr/bin/cliphist", "list").splitlines(), "delete fixture")
        key(28)
        time.sleep(.4)
        require(opened() and not copied.exists(), "copied deleted entry")
        key(103)
        until(lambda: not visible(), "back to pinned text")
        key(108)
        time.sleep(.4)
        require(not visible(), "stale image after failed preview")
        key(31, True)
        key(28)
        until(lambda: not opened(), "copy pinned text")
        require(copied.read_bytes() == marker, "text copy mismatch")
    require(marker not in (work / "rustid.log").read_bytes(), "clipboard log leak")
    print("Clipboard: private PNG preview, keyboard pins, filter, re-store, copy and deletion: OK")


def check(work, cleanup):
    require(re.fullmatch(r"[/a-zA-Z0-9._-]+", str(work)) and len(str(work)) < 75, "unsafe or long TMPDIR")
    for name in ("bin", "home", "rt", "data", "shared", "cache", "state", "config/rusti", "light/panel"):
        (work / name).mkdir(mode=0o700, parents=True)
    rt, cfg = work / "rt", work / "config/rusti"
    reminders = work / "state/rusti/reminders.json"
    reminders.parent.mkdir(mode=0o700)
    reminders.write_text(json.dumps([[int(time.time() // 60 - 1) * 60, "Private reminder"]]))
    reminders.chmod(0o600)
    agenda = reminders.parent / 'icloud/agenda.json'
    agenda.parent.mkdir(mode=0o700)
    stamp = int(time.time())
    groups = [['Home', [[stamp, stamp + 600, 'Calendar fixture'],
                        [stamp + 86400, stamp + 86700, 'Tomorrow']]],
              ['Work', [[stamp, stamp + 300, 'Meeting']]]]
    calls = work / 'sync.calls'
    sync = work / 'bin/cloud fixture'
    sync.write_text('''#!/usr/bin/python3 -I
import sys, os, json
from pathlib import Path
assert sys.argv[1:] == ['sync']
folder = Path(__file__).parent.parent
log = folder / 'sync.calls'
with log.open('a') as f:
    print('sync', file=f)
print('PRIVATE_SYNC_OUTPUT', file=sys.stderr)
attempt = len(log.read_text().splitlines())
if attempt > 2:
    import time
    for _ in range(250):
        if (folder / 'finish-sync').exists():
            sys.exit(1)
        time.sleep(.04)
    sys.exit(2)
file = folder / 'state/rusti/icloud/agenda.json'
stamp, groups = json.loads(file.read_text())
if attempt == 1:
    stamp += 1801
else:
    groups[1][1].append([stamp, stamp, 'New'])
tmp = file.with_suffix('.tmp')
os.umask(0o077)
tmp.write_text(json.dumps([stamp, groups]))
tmp.replace(file)
''')
    sync.chmod(0o700)
    agenda.write_text(json.dumps([stamp - 1801, groups]))
    agenda.chmod(0o600)
    for name in ("icons", "glib-2.0", "mime", "glycin-loaders"):
        (work / "shared" / name).symlink_to(Path("/usr/share") / name)
    (cfg / "theme.toml").write_bytes((ROOT / "config/theme.toml").read_bytes())
    (cfg / "style.css").write_text(style())
    (cfg / "config.toml").write_text(f'[calendar]\nauto_sync = true\nicloud_helper = "{sync}"\nshow_next = true\n[bar]\nwidth = 36\n[launcher]\nwallpaper_accents = true\nexport_umbriel_colors = true\n[animations]\nenabled = true\nduration_ms = 150\n')
    (work / "light/panel/max_brightness").write_text("100")
    (work / "light/panel/brightness").write_text("60")
    (work / "bin/umbriel").symlink_to("/usr/bin/umbriel")
    if os.getenv("RUSTI_CHECK_CLIPBOARD") == "1":
        (work / "bin/cliphist").symlink_to("/usr/bin/cliphist")
        copy = work / "bin/wl-copy"
        copy.write_text('#!/bin/sh\nexec /usr/bin/cat > "$HOME/copied"\n')
        copy.chmod(0o700)
    pactl = work / "bin/pactl"
    pactl.write_text('''#!/bin/sh
case "$*" in
subscribe) exec /usr/bin/sleep 120;;
get-default-sink) echo stub;;
get-source-mute*) echo 'Mute: no';;
'--format=json list sinks') echo '[{"name":"stub","description":"Test","mute":false,"volume":{"mono":{"value":32768,"value_percent":"50%"}}}]';;
--format=json*) echo '[]';;
*) exit 1;;
esac
''')
    pactl.chmod(0o700)
    node = blur["find_non_nvidia_render_node"]()
    require(node, "no non-NVIDIA render node")
    bus = f"unix:path={rt}/bus"
    env = dict(PATH=str(work / "bin"), HOME=str(work / "home"), TMPDIR=str(work), LANG="C.UTF-8",
               TZ="UTC0", XDG_RUNTIME_DIR=str(rt), XDG_DATA_HOME=str(work / "data"), XDG_DATA_DIRS=str(work / "shared"),
               XDG_CONFIG_HOME=str(work / "config"), XDG_CONFIG_DIRS=str(work / "config"),
               XDG_CACHE_HOME=str(work / "cache"), XDG_STATE_HOME=str(work / "state"),
               RUSTI_CONFIG_DIR=str(cfg), RUSTI_CONTROL_SOCKET=str(rt / "ctl"), RUSTI_RENDERER="cairo",
               RUSTI_BACKLIGHT_ROOT=str(work / "light"), GDK_BACKEND="wayland", GTK_A11Y="none",
               WLR_BACKENDS="headless", WLR_LIBINPUT_NO_DEVICES="1", WLR_RENDER_DRM_DEVICE=str(node),
               DBUS_SESSION_BUS_ADDRESS=bus, DBUS_SYSTEM_BUS_ADDRESS=bus)

    def start(name, *args):
        with (work / name).open("wb") as log:
            child = sp.Popen(args, env=env, cwd=work, stdin=sp.DEVNULL, stdout=log, stderr=log)
        cleanup.callback(stop, child)
        return child

    def run(*args):
        result = sp.run(args, env=env, cwd=work, stdin=sp.DEVNULL, capture_output=True, timeout=5)
        require(result.returncode == 0, f"{Path(args[0]).name} failed ({result.returncode})")
        return result.stdout

    (work / "bus.conf").write_text(f'''<busconfig><type>session</type><listen>{bus}</listen>
<auth>EXTERNAL</auth><policy context="default"><allow send_destination="*"/>
<allow receive_sender="*"/><allow own="*"/></policy></busconfig>''')
    dbus = start("bus.log", "/usr/bin/dbus-daemon", "--nofork", "--config-file=bus.conf")
    until((rt / "bus").is_socket, "private bus")
    peer(rt / "bus", dbus)
    start("logind.log", "/usr/bin/python3", "-I", "-c", LOGIND)
    until((work / "login-ready").is_file, "private login manager")
    start("bluez.log", "/usr/bin/python3", "-B", "-c", BLUEZ)
    until((work / "adapter").is_file, "private Bluetooth adapter")
    (work / "umbriel.toml").write_text('''[general]
autostart = []
xwayland = false
show_cheatsheet = false
[output.HEADLESS-1]
mode = "1920x1080@60"
scale = 1.0
''')
    compositor = start("umbriel.log", "/usr/bin/umbriel", "-c", work / "umbriel.toml")
    ipc = until(lambda: next(rt.glob("umbriel-wayland-*.sock"), None), "private Umbriel")
    display = ipc.stem.removeprefix("umbriel-")
    require(re.fullmatch(r"wayland-\d+", display), "invalid private display")
    peer(ipc, compositor)
    peer(rt / display, compositor)
    env.update(UMBRIEL_SOCKET=str(ipc), WAYLAND_DISPLAY=display)
    outputs = json.loads(run("/usr/bin/umbriel", "outputs", "--json"))
    require(len(outputs) == 1 and outputs[0]["name"] == "HEADLESS-1", "expected only HEADLESS-1")
    logical = outputs[0].get("logical_size") or outputs[0]
    require((logical["width"], logical["height"]) == SIZE, "expected 1920x1080 headless output")

    privacy = os.getenv("RUSTI_CHECK_PRIVACY") == "1"
    if privacy:
        env.update(PIPEWIRE_RUNTIME_DIR=str(rt), PIPEWIRE_REMOTE="pipewire-0")
        pipewire = start("pipewire.log", "/usr/bin/pipewire")
        until((rt / "pipewire-0").is_socket, "private PipeWire")
        peer(rt / "pipewire-0", pipewire)
        (work / "bin/pw-dump").symlink_to("/usr/bin/pw-dump")
        # Only null adapters with synthetic roles; no session manager or hardware.
        for name, kind, role in [("sink", "Audio/Sink", "Music"), ("mic", "Audio/Source", "Microphone"),
                                 ("camera", "Video/Source", "Camera"), ("screen", "Video/Source", "Screen")]:
            peer(rt / "pipewire-0", pipewire)
            run("/usr/bin/pw-cli", "create-node", "adapter", "{ factory.name=support.null-audio-sink "
                f"node.name=rusti.{name} media.class={kind} media.role={role} "
                "object.linger=true audio.position=[ FL FR ] "
                "adapter.auto-port-config={ mode=dsp monitor=true position=preserve } }")

    # No host /run, sysfs, home, devices or network; even an unexpected action is isolated.
    daemon = start("rustid.log", "/usr/bin/bwrap", "--unshare-all", "--as-pid-1", "--die-with-parent",
                   "--ro-bind", "/usr", "/usr", "--ro-bind", "/etc/fonts", "/etc/fonts",
                   "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib", "/lib64", "--symlink", "usr/bin", "/bin",
                   "--dev", "/dev", "--proc", "/proc", "--bind", work, work,
                   "--ro-bind", BIN / "rustid", "/rustid", "/rustid")
    until((rt / "ctl").is_socket, "sandboxed rustid")
    peer(rt / "ctl", daemon, sandbox=True)

    def layers():
        mapped = {}
        for layer in json.loads(run("/usr/bin/umbriel", "layers", "--json")):
            key = layer["namespace"]
            if layer["mapped"] and key in ("rusti-bar", "rusti-popup", "rusti-popup-backdrop"):
                require(layer["output"] == "HEADLESS-1" and key not in mapped, "unexpected or duplicate layer")
                mapped[key] = layer
        return mapped

    def ready():
        bar = layers().get("rusti-bar")
        return bar and bar["w"] == bar["exclusive_zone"] == 36 and bar["h"] == SIZE[1]

    def popup():
        current = layers()
        panel, backdrop = current.get("rusti-popup"), current.get("rusti-popup-backdrop")
        if panel and backdrop and tuple(backdrop[k] for k in "xywh") == (0, 0, *SIZE):
            return panel

    def toggle(opening):
        peer(rt / "ctl", daemon, sandbox=True)
        run(BIN / "rustictl", "toggle", "control-center")
        if opening:
            until(popup, "popup and full backdrop")
        else:
            until(lambda: set(layers()) == {"rusti-bar"}, "popup and backdrop dismissal")

    def frame(panel=None):
        if panel is None:
            panel = popup()
        require(panel, "lost popup or backdrop")
        x, y, w, h = (panel[k] for k in "xywh")
        require(36 <= x and 0 <= y and x + w <= SIZE[0] and y + h <= SIZE[1], "popup off screen")
        raw = run("/usr/bin/grim", "-t", "ppm", "-o", "HEADLESS-1", "-")
        image = Image.open(io.BytesIO(raw))
        require(image.size == SIZE, "unexpected capture scale")
        crop = image.crop((x, y, x + w, y + h))
        boxes = {key: box for key, rgb in COLORS.items() if (box := marker_box(crop, rgb))}
        return crop, boxes, x, y

    def page(name, target=None, media=False):
        # Let the 150 ms slide finish before deriving any click target.
        time.sleep(0.32)
        image, boxes, x, y = frame()
        require(name in boxes, f"missing rendered .cc-{name} ({image.width}x{image.height})")
        if name == "overview":
            bar = layers()["rusti-bar"]
            require(x == bar["x"] + bar["w"] + 10 and y + image.height == SIZE[1] - 28,
                    "overview margins")
            require(image.width == 396, f"unexpected overview width: {image.width}")
            require(not set(boxes).intersection(["back", *DETAILS]), "detail visible on overview")
            for key in ["audio-link", "power-link", "settings-link", "session-link", "heading",
                        "desk", "toggle", "slider", "caffeine", "lid-awake", "awake-status", "lid-status"]:
                require(key in boxes, f".cc-{key} not visible without scrolling")
            require(boxes["heading"][3] <= boxes["toggle"][1], "heading must precede controls")
            toggles = mask(image, COLORS["toggle"])
            counts = [len(bands(toggles.crop((0, t, image.width, b)).getprojection()[0]))
                      for t, b in bands(toggles.getprojection()[1])]
            require(counts == [2, 2, 2], f"expected three pairs of tiles, got {counts}")
            require(boxes["caffeine"][2] < boxes["lid-awake"][0] and
                    boxes["power-link"][3] <= boxes["caffeine"][1] and
                    boxes["toggle"][3] <= boxes["slider"][1], "quick toggles out of order")
            require(boxes["audio-link"][0] > image.width // 2, "audio link not on right")
            require("session" not in boxes, "session actions should be on their own page")
            if media:
                require(boxes["slider"][3] <= boxes["media-title"][1] < boxes["desk"][1], "misplaced media card")
            rows = mask(image, COLORS["slider"]).getprojection()[1]
            require(len(bands(rows)) == 2, "expected volume and brightness sliders")
            require(("media-title" in boxes) == media, "incorrect media visibility")
        else:
            require(set(boxes).intersection(["overview", *DETAILS]) == {name}, "unexpected page still visible")
            require("back" in boxes and boxes["back"][2] < image.width // 2 and boxes["back"][1] < 80,
                    "missing upper-left Back button")
            if name == "session-page":
                bottom = mask(image, (20, 237, 115)).getbbox()
                require(bottom and bottom[2] - bottom[0] > image.width // 2 and
                        24 <= bottom[3] - boxes["session"][1] <= 80, "session bar clipped or not compact")
                links = [boxes[f"{k}-link"] for k in DEVICES]
                require(all(r - l >= image.width * .8 for l, _, r, _ in links) and
                        all(a[3] <= b[1] for a, b in zip(links, links[1:])), "expected three full-width rows")
        if name == "settings-page" and target in EDITS and target not in ("apply", "reload-draft"):
            # The compact overview can leave a partially visible row above the footer.
            for _ in range(5):
                box = boxes.get(target)
                if box and box[3] - box[1] >= 24:
                    break
                scroll_settings(-16 if target in ("width-up", "icon_size-up") else 16)
                image, boxes, x, y = frame()
        if target:
            require(target in [*EDITS, *LINKS, "back", "read-all", "dismiss-group"] and target in boxes, f"missing {target} on {name}: {sorted(boxes)}")
            l, t, r, b = boxes[target]
            require(r - l >= 16 and b - t >= 16, f"clipped .cc-{target}")
            click(pointer, frame, x + (l + r) // 2, y + (t + b) // 2)

    until(ready, "36 px full-height bar")
    if privacy:
        def indicators():
            raw = run("/usr/bin/grim", "-t", "ppm", "-o", "HEADLESS-1", "-")
            rail = Image.open(io.BytesIO(raw)).crop((0, 0, 36, SIZE[1]))
            return {k for k, color in PRIVACY.items() if mask(rail, color).histogram()[255] > 45}

        active = set()
        require(not indicators(), "unexpected idle indicators")
        for disconnect in (False, True):
            for name in PRIVACY:
                peer(rt / "pipewire-0", pipewire)
                run("/usr/bin/pw-link", *(["-d"] if disconnect else []),
                    f"rusti.{name}:monitor_FL", "rusti.sink:playback_FL")
                active.symmetric_difference_update({name})
                until(lambda: indicators() == active, f"capture indicators {active}")
                require(ready(), "capture changed bar size")
        print("Privacy: private PipeWire null sources, concurrent indicators and removal: OK")

    def delivered():
        status = run(BIN / "rustictl", "status", "--json")
        require(b"Private reminder" not in status, "private reminder in status")
        return json.loads(status)["notification_count"] == 1 and json.loads(reminders.read_text()) == []

    until(delivered, "overdue calendar reminder on startup")
    until(lambda: json.loads(agenda.read_text())[0] == stamp, "automatic stale iCloud refresh")
    run(BIN / "rustictl", "notification", "clear")
    pointer = blur["VirtualPointer"](rt, display, compositor.pid, *SIZE)
    cleanup.callback(pointer.close)

    def select_calendar(color):
        def locate():
            image, _, left, top = frame()
            box = mask(image, color).getbbox()
            if box:
                x, y, right, bottom = box
                return left + (x + right) // 2, top + (y + bottom) // 2
        point = until(locate, f"calendar control {color}")
        click(pointer, frame, *point)

    def future_date(press, first=False):
        peer(rt / display, compositor)
        raw = run("/usr/bin/grim", "-t", "ppm", "-o", "HEADLESS-1", "-")
        rail = Image.open(io.BytesIO(raw)).crop((0, 0, 36, SIZE[1]))
        clock = mask(rail, (211, 65, 109)).getbbox()
        require(clock, "private clock button")
        x, y = (clock[0] + clock[2]) // 2, (clock[1] + clock[3]) // 2
        pointer._wire(5, 1, pointer._args(pointer._now(), x, y, *SIZE))
        pointer._wire(5, 4)
        def next_visible():
            raw = run("/usr/bin/grim", "-t", "ppm", "-o", "HEADLESS-1", "-")
            return mask(Image.open(io.BytesIO(raw)), (148, 116, 187)).histogram()[255] > 100
        until(next_visible, "next event on clock hover")
        pointer.click(x, y)
        until(popup, "calendar popup")
        def event_visible():
            return mask(frame()[0], (185, 74, 54)).histogram()[255] > 200
        def count_rows():
            return len(bands(mask(frame()[0], (185, 74, 54)).getprojection()[1]))
        until(lambda: count_rows() == (2 if first else 3), "two iCloud calendars")
        def dots(n):
            crop = frame()[0]
            return all(len(bands(mask(crop, color).getprojection()[1])) == n
                       for color in [(138, 187, 255), (129, 210, 165)])
        if first:
            until(lambda: dots(1), "distinct iCloud source dots")
            select_calendar((234, 123, 141))
            until(lambda: dots(2), "matching source dots in filter and agenda")
            select_calendar((18, 166, 153))
            until(lambda: count_rows() == 1, "one calendar hidden")
            require(calls.read_text().splitlines() == ['sync'], "duplicate sync")
            select_calendar((211, 74, 190))
            until(lambda: count_rows() == 2, "Refresh with one source hidden")
            select_calendar((18, 166, 153))
            until(lambda: count_rows() == 3, "calendar restored after Refresh")
            select_calendar((234, 123, 141))
            select_calendar((211, 74, 190))
            until(lambda: len(calls.read_text().splitlines()) == 3, "pending sync")
            press(1)
            until(lambda: not popup(), "dismiss calendar while syncing")
            pointer.click(x, y)
            until(popup, "reopen calendar while syncing")
            until(lambda: count_rows() == 3, "previous agenda while syncing")
            (work / 'finish-sync').touch()
            until(lambda: mask(frame()[0], (232, 131, 81)).getbbox(), "sync failure visible")
            require(count_rows() == 3, "failed sync lost snapshot")
        # The GTK default can draw a dark arrow on a dark calendar. Check
        # the glyph inside the marked button, away from borders and labels.
        def themed_arrow():
            image = frame()[0]
            box = marker_box(image, (55, 202, 165))
            if not box:
                return False
            x, y = (box[0] + box[2]) // 2, (box[1] + box[3]) // 2
            arrow = image.crop((x - 6, y - 6, x + 6, y + 6))
            return mask(arrow, (230, 232, 238)).histogram()[255] >= 3
        until(themed_arrow, "calendar navigation uses theme foreground")
        select_calendar((55, 202, 165))  # next year, including near midnight
        def themed_day():
            crop = frame()[0]
            box = mask(crop, (254, 97, 50)).getbbox()
            return box and mask(crop.crop(box), (122, 162, 247)).histogram()[255] > 150
        until(themed_day, "selected date in theme accent")
        until(lambda: not event_visible(), "iCloud event hidden on a different day")

    with keyboard(work, env, compositor, run) as key:
        future_date(key, first=True)
        snapshot = agenda.read_text()
        select_calendar((117, 77, 190))
        key(30)  # a
        key(28)  # Enter
        until(lambda: len(json.loads(reminders.read_text())) == 1, "calendar add")
        saved = json.loads(reminders.read_text())[0]
        require(saved[0] > time.time() + 86400 and saved[1] == "a", "wrong selection or title")
        require(reminders.stat().st_mode & 0o777 == 0o600, "reminder permissions")
        key(1)
        until(lambda: not popup(), "calendar dismissal")
        future_date(key)
        select_calendar((202, 67, 106))
        until(lambda: json.loads(reminders.read_text()) == [], "calendar delete")
        key(1)
        until(lambda: not popup(), "calendar dismissal after delete")
    require(agenda.read_text() == snapshot, "local reminder edit changed iCloud data")
    require(calls.read_text().splitlines() == ['sync'] * 3, 'unexpected sync calls')
    require(b'PRIVATE_SYNC_OUTPUT' not in (work / 'rustid.log').read_bytes(), 'sync output leaked')
    print("Calendar: automatic sync, clock hover, colors, filters, Refresh, failure, reminder add/reopen/delete: OK")
    toggle(True)
    # Only arm each action once on the isolated desktop; never confirm it.
    def hit(key, button=272):
        peer(rt / "bus", dbus)
        peer(rt / "ctl", daemon, sandbox=True)
        peer(rt / display, compositor)
        time.sleep(.35)
        _, boxes, x, y = frame()
        require(key in boxes, f"missing target {key}: {sorted(boxes)}")
        l, t, r, b = boxes[key]
        click(pointer, frame, x + (l+r)//2, y + (t+b)//2, button)

    page("overview")
    for key in ("logout", "restart"):
        page("overview", "session-link")
        page("session-page")
        hit(key)
        until(lambda: "confirm-banner" in frame()[1], f"{key} confirmation")
        toggle(False)
        toggle(True)
        page("overview")
        require("confirm-banner" not in frame()[1], "confirmation survived dismissal")
    def locks(idle, lid):
        def match():
            state = json.loads(run(BIN / "rustictl", "status", "--json"))
            return state["caffeine_active"] == idle and state["lid_awake_active"] == lid
        until(match, f"expected Caffeine={idle}, Lid Awake={lid}")

    def width(key):
        box = frame()[1][key]
        return box[2] - box[0]

    locks(False, False)
    off = width("awake-status")
    hit("caffeine")
    locks(True, False)
    hit("lid-awake")
    locks(True, True)
    hit("caffeine")
    locks(False, True)
    hit("caffeine", 273)
    hit("back")
    locks(False, True)
    hit("caffeine", 273)
    hit("duration-15")
    locks(True, True)
    toggle(False)
    toggle(True)
    page("overview")
    locks(True, True)
    require(width("awake-status") > off * 2, "Caffeine end time missing")
    hit("lid-awake")
    locks(True, False)
    hit("caffeine")
    locks(False, False)
    until(lambda: width("awake-status") == off, "Caffeine timer not cleared")
    expected = ["held idle", "held handle-lid-switch:sleep", "released idle", "held idle",
                "released handle-lid-switch:sleep", "released idle"]
    until(lambda: (work / "logind.log").read_text().splitlines() == expected, "private lock lifetimes")
    print("Caffeine and Lid Awake: direct clicks, independent locks, duration, reopen and cancel: OK")
    quiet_off = width("timed")
    hit("dnd", 273)
    hit("duration-15")
    def quiet():
        return json.loads(run(BIN / "rustictl", "status", "--json"))["dnd_active"]
    until(quiet, "timed DND")
    page("overview")
    toggle(False)
    toggle(True)
    page("overview")
    require(quiet() and width("timed") > quiet_off * 2, "timed DND not restored on reopen")
    hit("dnd")
    until(lambda: not quiet(), "normal toggle cancels timed DND")
    print("Session: guarded logout/restart; Caffeine picker, timed DND, reopen and cancel: OK")
    for name in PAGES:
        page("overview", f"{name}-link")
        page(f"{name}-page", "back")
    for name in DEVICES:
        page("overview", "session-link")
        page("session-page", f"{name}-link")
        page(f"{name}-page", "back")

    def scroll_settings(delta):
        image, boxes, x, y = frame()
        require("settings-page" in boxes, "scroll outside Settings")
        pointer._wire(5, 1, pointer._args(pointer._now(), x + image.width // 2, y + image.height // 2, *SIZE))
        pointer._wire(5, 4)
        time.sleep(0.08)
        pointer._wire(5, 3, pointer._args(pointer._now(), 0, (delta * 256) & 0xffffffff))
        pointer._wire(5, 4)
        time.sleep(.25)

    def check_switch(accent, foreground):
        # Leave the switch track painted by GTK and the actual theme.
        page("settings-page")
        scroll_settings(52)

        def matches():
            image = frame()[0]
            outline = mask(image, (254, 97, 50))
            for top, bottom in bands(outline.getprojection()[1]):
                box = outline.crop((0, top, image.width, bottom)).getbbox()
                track = image.crop((box[0], top, box[2], bottom))
                if (mask(track, accent).histogram()[255] > 120 and
                        mask(track, foreground).histogram()[255] > 100):
                    return True
            return False

        until(matches, f"checked Settings switch using {accent}")
        page("settings-page", "back")
        page("overview", "settings-link")

    config = cfg / "config.toml"
    before_panel = config.read_bytes()
    page("overview", "customize-link")
    page("customize-page", "tile-remove-0")
    page("customize-page", "project-colors")
    page("customize-page", "widgets")
    page("customize-page", "desktop-clock")
    page("customize-page", "back")
    require(config.read_bytes() == before_panel, "Back committed quick controls")
    page("overview", "customize-link")
    page("customize-page", "tile-down-0")
    changed = before_panel + b"\n# External panel edit\n"
    config.write_bytes(changed)
    page("customize-page", "apply")
    until(lambda: "conflict" in frame()[1], "visible panel conflict")
    require(config.read_bytes() == changed, "panel overwrote an external edit")
    page("customize-page", "reload-draft")
    # Apply is insensitive on a clean draft. Make a change to verify the
    # reloaded editor is usable and based on the external writer's version.
    page("customize-page", "tile-down-0")
    until(lambda: "apply" in frame()[1] and "conflict" not in frame()[1], "reloaded customize editor")
    # The moved row must keep keyboard focus even though its buttons were rebuilt.
    time.sleep(.35)
    with keyboard(work, env, compositor, run) as key:
        key(57)  # Space moves Wi-Fi down once more.
    page("customize-page", "apply")
    def saved_controls():
        return tomllib.loads(config.read_text()).get("control_center", {}).get("tiles", [])
    until(lambda: saved_controls()[:3] == ["bluetooth", "quiet", "wifi"], "saved tile order")
    require("# External panel edit" in config.read_text(), "lost external comment after reload")
    page("customize-page", "back")
    toggle(False)
    toggle(True)
    page("overview", "customize-link")
    page("customize-page", "reset-panel")
    page("customize-page", "apply")
    until(lambda: saved_controls() == ["wifi","bluetooth","quiet","power","caffeine","lid-awake"],
          "restored default controls")
    page("customize-page", "back")
    page("overview")
    locks(False, False)
    print("Customize: cancel, reorder, persist, restore, unchanged sleep controls: OK")
    page("overview", "customize-link")
    page("customize-page", "widgets")
    page("customize-page", "desktop-clock")
    page("customize-page", "bar-tasks")
    page("customize-page", "apply")
    def placements(value):
        data = tomllib.loads(config.read_text())
        return (data.get("desktop_widgets", {}).get("clock") is value
                and data.get("bar_extensions", {}).get("tasks") is value)
    until(lambda: placements(True), "two independent widget placements")
    page("customize-page", "widgets")
    page("customize-page", "desktop-clock")
    page("customize-page", "bar-tasks")
    page("customize-page", "apply")
    until(lambda: placements(False), "disable both placements")
    page("customize-page", "back")
    print("Widgets: independent bar and desktop edits, cancel, Apply and disable OK")
    original = config.read_text()
    page("overview", "settings-link")
    page("settings-page", "profile-mist")
    page("settings-page", "width-up")
    page("settings-page", "back")
    require(config.read_text() == original, "Back wrote pending changes")
    page("overview", "settings-link")
    page("settings-page", "width-up")
    page("settings-page", "profile-mist")
    page("settings-page", "icon_size-up")
    # Reject the entire live transition, even though the settings file saved.
    stylesheet = cfg / "style.css"
    good_style = stylesheet.read_bytes()
    stylesheet.write_text(".rusti-bar { color: #notvalid; }")
    page("settings-page", "apply")
    until(lambda: "conflict" in frame()[1], "rejected stylesheet shown in editor")
    require("width = 38" in config.read_text() and ready(), "partial apply after invalid CSS")
    require(json.loads(run(BIN / "rustictl", "status", "--json"))["last_error"], "missing CSS error")
    stylesheet.write_bytes(good_style)
    run(BIN / "rustictl", "reload")
    until(lambda: layers()["rusti-bar"]["exclusive_zone"] == 38, "live bar width")
    require(not json.loads(run(BIN / "rustictl", "status", "--json"))["last_error"], "stale CSS error")
    page("settings-page", "reload-draft")
    saved = config.read_text()
    require("width = 38" in saved and "icon_size = 20" in saved, "settings not saved")
    colors = cfg / "umbriel-colors.toml"
    require('profile = "mist"' in saved and "wallpaper_accents = false" in saved, "fixed profile not saved")
    until(lambda: colors.exists() and '#99c5f5ff' in colors.read_text(), "Mist export")
    check_switch((153, 197, 245), (238, 245, 255))
    page("settings-page", "profile-custom")
    page("settings-page", "apply")
    until(lambda: '#7aa2f7ff' in colors.read_text(), "custom colors restored")
    check_switch((122, 162, 247), (230, 232, 238))
    page("settings-page", "profile-wallpaper")
    page("settings-page", "apply")
    until(lambda: "wallpaper_accents = true" in config.read_text(), "wallpaper re-enabled")
    require((cfg / "theme.toml").read_bytes() == (ROOT / "config/theme.toml").read_bytes(), "theme overwritten")
    saved = config.read_text()
    print("Profiles: cancel, stylesheet recovery, Mist, Custom, switch colors, Wallpaper and live export: OK")
    page("settings-page", "back")
    page("overview", "settings-link")
    page("settings-page", "width-up")
    external = saved + "\n# concurrent edit\n"
    config.write_text(external)
    page("settings-page", "apply")
    until(lambda: "conflict" in frame()[1], "visible settings conflict")
    require(config.read_text() == external, "concurrent edit overwritten")
    page("settings-page", "reload-draft")
    page("settings-page", "width-up")
    until(lambda: "apply" in frame()[1] and "conflict" not in frame()[1], "reloaded settings editor")
    page("settings-page", "apply")
    until(lambda: layers()["rusti-bar"]["exclusive_zone"] == 40, "saved settings after reload")
    require("# concurrent edit" in config.read_text(), "lost external edit after reload")
    page("settings-page", "back")
    config.write_text(original)
    until(ready, "restored bar width")
    page("overview", "audio-link")
    page("audio-page")
    toggle(False)
    toggle(True)
    page("overview")
    cover = work / "cache/media-art/Private Cover.png"
    cover.parent.mkdir(exist_ok=True)
    Image.new("RGB", (140, 96), (16, 231, 82)).save(cover)
    player = start("player.log", "/usr/bin/python3", "-B", ROOT / "scripts/mock-tray-mpris.py", "--ready-file", "ready", "--cover", cover.as_uri())
    until((work / "ready").is_file, "private MPRIS player")

    def media_visible(expected):
        # During resize Umbriel can report the new y with the old buffer height.
        # Sample only a bottom-aligned frame; page() checks the result again.
        panel = popup()
        if not panel or panel["y"] + panel["h"] != SIZE[1] - 28:
            return False
        return ("media-title" in frame(panel)[1]) == expected

    until(lambda: media_visible(True), "active media controls")
    page("overview", media=True)

    def cover_area():
        return mask(frame()[0], (16, 231, 82)).histogram()[255]

    until(lambda: cover_area() > 1200, "local MPRIS cover")
    peer(rt / "bus", dbus)
    run("/usr/bin/busctl", "--address=" + bus, "call", "org.mpris.MediaPlayer2.rusti_test",
        "/org/mpris/MediaPlayer2", "org.mpris.MediaPlayer2.Player", "Next")
    until(lambda: cover_area() == 0, "clear art when the next track lacks a cover")
    page("overview", media=True)
    require(b"Private%20Cover" not in run(BIN / "rustictl", "status", "--json"), "cover URI leaked")
    print("Media: private local artwork and next-track fallback: OK")
    stop(player)
    until(lambda: media_visible(False), "media dismissal")
    page("overview")
    toggle(False)
    # Exercise app rules and fullscreen against an actual private bus and surface.
    def counters():
        data = run(BIN / "rustictl", "status", "--json")
        require(b"PrivateSubject" not in data and b"Silent.App" not in data, "notification leak")
        return json.loads(data)

    def notification_owner():
        peer(rt / "bus", dbus)
        pid = peer(rt / "ctl", daemon, sandbox=True)
        owner = run("/usr/bin/busctl", "--address=" + bus, "call", "org.freedesktop.DBus",
                    "/org/freedesktop/DBus", "org.freedesktop.DBus", "GetConnectionUnixProcessID",
                    "s", "org.freedesktop.Notifications")
        require(owner.strip() == f"u {pid}".encode(), "unexpected notification owner")

    def send(app):
        notification_owner()
        run("/usr/bin/notify-send", "-t", "0", "-a", app, "PrivateSubject")

    def attention(agent, session="1"):
        notification_owner()
        hook = sp.run([ROOT / "scripts/rusti-agent-attention", agent], input=b'{"prompt":"PrivateSubject"}',
                      env=dict(env, RUSTI_SESSION=session), cwd=work, capture_output=True, timeout=4)
        require(hook.returncode == 0 and not hook.stdout and not hook.stderr, "unexpected hook output")

    def toast_visible():
        return any(l["mapped"] and l["namespace"] == "rusti-notification"
                   for l in json.loads(run("/usr/bin/umbriel", "layers", "--json")))

    config.write_text(original + '\n[notifications]\nfullscreen_dnd = true\n[muted_apps]\n"Silent.App" = true\n')
    run(BIN / "rustictl", "reload")
    attention("claude", session="0")
    attention("PrivateSubject")
    require(counters()["notification_count"] == 0, "agent hook did not ignore foreign input")
    attention("claude")
    until(lambda: counters()["notification_unread"] == 1 and toast_visible(), "agent attention")
    run(BIN / "rustictl", "notification", "clear")
    until(lambda: not toast_visible() and counters()["notification_count"] == 0, "agent dismissal")
    send("Silent.App")
    until(lambda: counters()["notification_unread"] == 1, "muted history")
    require(not toast_visible() and counters()["notification_toasts"] == 0, "muted toast")
    send("Other")
    until(toast_visible, "normal toast")
    send("Silent.App")
    until(lambda: counters()["notification_unread"] == 3, "interleaved history")
    toggle(True)
    page("overview", "session-link")
    page("session-page", "history-link")
    until(lambda: "app-group" in frame()[1], "app group heading")
    require(counters()["notification_unread"] == 3, "opening must not read unseen items")
    page("history-page", "dismiss-group")
    until(lambda: counters()["notification_unread"] == 1, "dismiss displayed group")
    page("history-page", "read-all")
    until(lambda: counters()["notification_unread"] == 0, "read grouped history")
    page("history-page", "back")
    toggle(False)
    peer(rt / display, compositor)
    window = start("fullscreen.log", "/usr/bin/python3", "-I", "-c", """
import gi
gi.require_version('Gtk', '4.0')
from gi.repository import GLib, Gtk
window = Gtk.Window()
window.fullscreen()
window.present()
GLib.MainLoop().run()
""")
    until(lambda: counters()["dnd_active"] and not toast_visible(), "fullscreen DND")
    attention("codex")
    until(lambda: counters()["notification_count"] == 2, "agent fullscreen history after group removal")
    require(not toast_visible() and counters()["notification_toasts"] == 0, "agent bypassed DND")
    print("Agent attention: opt-in, silent hook output, private toast and DND: OK")
    stop(window)
    until(lambda: not counters()["dnd_active"], "leave fullscreen")
    require(not toast_visible() and counters()["notification_toasts"] == 0, "replayed toast")
    run(BIN / "rustictl", "notification", "clear")
    config.write_text(original)
    run(BIN / "rustictl", "reload")
    require(b"PrivateSubject" not in (work / "rustid.log").read_bytes(), "notification log leak")
    print("Notifications: private app groups, mute, unread, fullscreen and no replay: OK")
    peer(rt / "ctl", daemon, sandbox=True)
    if os.getenv("RUSTI_CHECK_CLIPBOARD") == "1":
        check_clipboard(work, env, compositor, run)
    # Only the sandboxed recorder can run. Neither publishing data nor opening the
    # table should start it, and two clicks must not spawn parallel transactions.
    producer = work / "packages.py"
    recorder = work / "record.py"
    log = work / "update.log"
    checks = work / "checks.log"
    payload = {"text": "16", "class": "new", "panel": {"title": "System updates",
               "subtitle": "16 system updates · Checked 12:00", "sections": [
                   {"title": f"package-{n:02}", "summary": "1.2.3-1 → 1.2.4-1"} for n in reversed(range(16))]}}
    payload["panel"]["sections"][0] = {"title": "x" * 64, "summary": "1" * 45 + " → " + "2" * 45}
    finish = work / "finish-check"
    producer.write_text(f"""import time, os
with open({str(checks)!r}, 'a') as f: print('check', file=f)
with open({str(checks)!r}) as f: n = len(f.readlines())
if n == 2:
    while not os.path.exists({str(finish)!r}): time.sleep(0.05)
results = [{json.dumps(payload, ensure_ascii=False)!r}, '{{"text":"0","class":"ready"}}', '{{"text":"?","class":"unavailable"}}']
print(results[n-1 if n <= 3 else 0], flush=True)
time.sleep(90)
""")
    release = work / "release-recorder"
    recorder.write_text(f"""import sys, time, json, os
with open({str(log)!r}, 'a') as f: print(json.dumps(sys.argv[1:]), file=f)
deadline = time.monotonic() + 30
while not os.path.exists({str(release)!r}) and time.monotonic() < deadline:
    time.sleep(0.05)
""")
    config.write_text(original.replace('[bar]', '[bar]\nstart=["widget:updates"]') + f'''
[widgets.updates]
stream = true
command = ["/usr/bin/python3", "-I", "{producer}"]
on_update = ["/usr/bin/python3", "-I", "{recorder}", "one arg", "$HOME"]
''')
    run(BIN / "rustictl", "reload")

    def updates_widget():
        raw = run("/usr/bin/grim", "-t", "ppm", "-o", "HEADLESS-1", "-")
        return mask(Image.open(io.BytesIO(raw)).crop((0, 0, 36, SIZE[1])), (34, 86, 230)).getbbox()

    l, t, right, bottom = until(updates_widget, "private updates widget")
    pointer.click((l + right) // 2, (t + bottom) // 2)
    until(popup, "package table")
    time.sleep(0.35)
    image, _, x, y = frame()
    require(460 <= image.width <= 560 and image.height <= 600, "unbounded update list")

    def refresh():
        image, _, left, top = frame()
        box = mask(image, (89, 59, 234)).getbbox()
        require(box and box[1] < 70, "Refresh button missing")
        point = left + (box[0] + box[2]) // 2, top + (box[1] + box[3]) // 2
        click(pointer, frame, *point)
        return point

    def wait_check(number):
        until(lambda: checks.read_text().splitlines() == ["check"] * number and
              mask(frame()[0], (89, 59, 234)).getbbox(), "manual refresh result")
        time.sleep(0.2)
        require(not log.exists(), "refresh started the installer")
        require(bool(mask(frame()[0], (238, 74, 130)).getbbox()) == (number == 4), "unexpected Update action")

    point = refresh()
    until(lambda: checks.read_text().splitlines() == ["check"] * 2 and
          mask(frame()[0], (88, 227, 195)).getbbox(), "busy refresh")
    pointer.click(*point)
    time.sleep(0.2)
    require(checks.read_text().splitlines() == ["check"] * 2, "parallel refresh")
    finish.touch()
    wait_check(2)  # zero
    pointer.click(1000, 700)
    until(lambda: set(layers()) == {"rusti-bar"}, "dismiss empty table")
    pointer.click((l + right) // 2, (t + bottom) // 2)
    until(popup, "open from zero count")
    time.sleep(0.25)
    refresh()
    wait_check(3)  # unavailable
    refresh()
    wait_check(4)  # packages again
    image, _, x, y = frame()
    box = mask(image, (238, 74, 130)).getbbox()
    require(box and box[1] < 70 and not log.exists(), "missing or premature Update action")
    cx, cy = x + (box[0] + box[2]) // 2, y + (box[1] + box[3]) // 2
    click(pointer, frame, cx, cy)
    until(log.exists, "explicit update request")
    until(lambda: set(layers()) == {"rusti-bar"}, "handoff to update terminal")
    run(BIN / "rustictl", "reload")
    pointer.click((l + right) // 2, (t + bottom) // 2)
    until(popup, "reopen during update")
    time.sleep(0.25)
    pointer.click(cx, cy)
    time.sleep(0.25)
    require(popup() and checks.read_text().splitlines() == ["check"] * 4, "lost busy state during reload")
    release.touch()
    until(lambda: checks.read_text().splitlines() == ["check"] * 5, "post-update check")
    require(log.read_text().splitlines() == [json.dumps(["one arg", "$HOME"])], "update argv or duplicate launch")
    until(lambda: mask(frame()[0], (89, 59, 234)).getbbox(), "post-update refresh complete")
    config.write_text(original)
    run(BIN / "rustictl", "reload")
    until(lambda: not popup(), "updates popup teardown")
    print("Updates: private package table, Refresh, zero, retry, explicit argv, duplicate guard and recheck: OK")
    peer(rt / "bus", dbus)
    until(lambda: counters()["notification_count"] == 0, "empty notification history")
    start("battery.log", "/usr/bin/python3", "-I", "-c", BATTERY)
    until(lambda: counters()["notification_unread"] == 1 and toast_visible(), "low battery alert")
    requests = work / "profile.log"
    require(not requests.exists(), "changed profile without consent")
    config.write_text(original + '\n[battery]\npower_saver = true\n')
    run(BIN / "rustictl", "reload")
    until(lambda: requests.exists() and requests.read_text().strip(), "private power saver request")
    run(BIN / "rustictl", "reload")
    require(requests.read_text().splitlines() == ["power-saver"], "unexpected profile requests")
    require(counters()["notification_count"] == 1, "duplicate battery warning")
    print("Battery: private UPower alert and opt-in Power Saver on reload: OK")
    run(BIN / "rustictl", "quit")
    require(daemon.wait(timeout=5) == 0 and not (rt / "ctl").exists(), "unclean rustid shutdown")
    require(requests.read_text().splitlines() == ["power-saver"], "late profile request")
    require(b"Private reminder" not in (work / "rustid.log").read_bytes(), "reminder in log")
    require(calls.read_text().splitlines() == ['sync'] * 3, 'sync repeated during reload')
    require(not re.search(rb"Gtk-WARNING|Gtk-CRITICAL|Gdk-|GLib-|panicked at", (work / "rustid.log").read_bytes()),
            "GTK or runtime diagnostic in private daemon")


def interrupted(*_):
    raise SystemExit("interrupted")


if __name__ == "__main__":
    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupted)
    with tempfile.TemporaryDirectory(prefix="cc-", dir=os.environ.get("TMPDIR")) as tmp, ExitStack() as cleanup:
        check(Path(tmp).resolve(), cleanup)
    print("Control Center: 1080p overview, Settings, seven other detail pages, Back, reopen and private media: OK")
