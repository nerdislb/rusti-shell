#!/usr/bin/env python3
"""Exercise screenshots, the result card and recordings on a private headless desktop.

grim and the thumbnailer are real. slurp, wl-copy, the editor, the text
recognition and the recorder are stand-ins: no real GPU recording is ever made here.
"""
from contextlib import ExitStack
import fcntl
import io
import json
import os
from pathlib import Path
import re
import runpy
import signal
import socket
import socketserver
import subprocess as sp
import sys
import tempfile
import threading
import time

from PIL import Image

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/release"
cc = runpy.run_path(str(ROOT / "scripts/check-control-center.py"))
blur, mask, bands, peer, keyboard, click = (cc[k] for k in ("blur", "mask", "bands", "peer", "keyboard", "click"))
require, until, stop, SIZE = (cc[k] for k in ("require", "until", "stop", "SIZE"))

CARD = (235, 13, 107)
ACTION = (13, 107, 235)
PROBLEM = (240, 201, 14)
CLOSE = (99, 21, 180)
RECORDING = (19, 180, 160)
MARKERS = f"""
.capture-card {{ background: rgb{CARD}; }}
.capture-card .capture-action.capture-action {{ background: rgb{ACTION}; color: rgb{ACTION}; }}
.capture-card.problem .capture-icon {{ background: rgb{PROBLEM}; }}
.capture-card .capture-close.capture-close {{ background: rgb{CLOSE}; }}
.rusti-bar .recording-indicator.recording-indicator {{ background: rgb{RECORDING}; }}
.capture-card .capture-action.capture-action:hover, .capture-card .capture-close.capture-close:hover,
.rusti-bar .recording-indicator.recording-indicator:hover {{ box-shadow: inset 0 0 0 3px #2cfa8c; }}
"""

# Four flat quadrants and a focused entry. Its text shows who receives the keyboard.
WINDOW = """
import gi
gi.require_version('Gtk', '4.0')
from gi.repository import Gdk, GLib, Gtk
from pathlib import Path
css = Gtk.CssProvider()
css.load_from_string('''window { background: #204060; }
.a { background: #c03020; } .b { background: #20a040; } .c { background: #3050d0; }
entry { font-size: 30px; }''')
Gtk.StyleContext.add_provider_for_display(Gdk.Display.get_default(), css, 800)
window = Gtk.Window(decorated=False, default_width=1700, default_height=1000)
grid = Gtk.Grid(row_homogeneous=True, column_homogeneous=True)
for i, name in enumerate('abc'):
    grid.attach(Gtk.Box(hexpand=True, vexpand=True, css_classes=[name]), i % 2, i // 2, 1, 1)
entry = Gtk.Entry(valign=Gtk.Align.START, halign=Gtk.Align.START)
entry.connect('changed', lambda e: Path('typed').write_text(e.get_text()))
grid.attach(entry, 1, 1, 1, 1)
window.set_child(grid)
window.present()
entry.grab_focus()
GLib.MainLoop().run()
"""

FILES = """
from gi.repository import Gio, GLib
from pathlib import Path
bus = Gio.bus_get_sync(Gio.BusType.SESSION)
info = Gio.DBusNodeInfo.new_for_xml('<node><interface name="org.freedesktop.FileManager1">'
    '<method name="ShowItems"><arg type="as" direction="in"/><arg type="s" direction="in"/></method>'
    '</interface></node>')
def called(conn, sender, path, iface, method, params, invocation):
    Path('shown').write_text(params.unpack()[0][0])
    invocation.return_value(None)
bus.register_object('/org/freedesktop/FileManager1', info.interfaces[0], called, None, None)
Gio.bus_own_name_on_connection(bus, 'org.freedesktop.FileManager1', Gio.BusNameOwnerFlags.NONE,
                               lambda *_: Path('files-ready').touch(), None)
GLib.MainLoop().run()
"""

FAKES = {
    "slurp": """
answer = (work / 'slurp.answer').read_text()
with (work / 'slurp.log').open('a') as log:
    print(answer, file=log)
(work / 'selecting').touch()
while answer == 'wait' and not (work / 'slurp.release').exists():
    time.sleep(.02)
(work / 'selecting').unlink()
if answer in ('cancel', 'wait'):
    sys.exit(1)
print(answer)
""",
    "wl-copy": """
assert sys.argv[1] == '--type'
data = sys.stdin.buffer.read()
(work / 'clipboard').write_bytes(sys.argv[2].encode() + b'\\n' + data)
""",
    "paint": """
# Like many editors, writes in place, and only after the card has gone.
path = Path(sys.argv[-1])
(work / 'edited').write_text(json.dumps([sys.argv[1:-1], str(path)]))
while not (work / 'editor.release').exists():
    time.sleep(.02)
with path.open('r+b') as file:
    file.seek(0, 2)
    file.write(b'edited')
(work / 'edited').write_text('done')
""",
    "read-text": """
assert sys.argv[1] == '-l' and sys.argv[-1] == 'stdout' and Path(sys.argv[-2]).stat().st_size
sys.stdout.write((work / 'ocr.answer').read_text())
""",
    "gpu-screen-recorder": """
import signal
mode = (work / 'recorder.mode').read_text()
log = (work / 'recorder.log').open('a', buffering=1)
print(json.dumps(sys.argv[1:]), file=log)
if mode == 'fail':
    print('PRIVATE_RECORDER_OUTPUT', file=sys.stderr)
    sys.exit(23)
file = open(sys.argv[-1], 'ab', buffering=0)
def finish(number, _):
    print(signal.Signals(number).name, file=log)
    if mode == 'hang':
        return
    time.sleep(.6)
    file.write(b'finalised')
    print('done', file=log)
    os._exit(0)
for number in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
    signal.signal(number, finish)
file.write(b'frames ')
(work / 'recorder.pid').write_text(str(os.getpid()))
while True:
    signal.pause()
""",
}


def check(work, cleanup, shots):
    require(re.fullmatch(r"[/a-zA-Z0-9._-]+", str(work)) and len(str(work)) < 75, "unsafe or long TMPDIR")
    for name in ("bin", "home", "rt", "data", "shared", "cache", "state", "config/rusti", "light"):
        (work / name).mkdir(mode=0o700, parents=True)
    rt, cfg, home = work / "rt", work / "config/rusti", work / "home"
    for name in ("icons", "glib-2.0", "mime", "glycin-loaders"):
        (work / "shared" / name).symlink_to(Path("/usr/share") / name)
    for name in ("umbriel", "grim", "glycin-thumbnailer", "bwrap"):
        (work / "bin" / name).symlink_to(Path("/usr/bin") / name)
    for name, body in FAKES.items():
        tool = work / "bin" / name
        tool.write_text("#!/usr/bin/python3 -I\nimport json, os, sys, time\nfrom pathlib import Path\n"
                        f"work = Path({str(work)!r})\n{body}")
        tool.chmod(0o700)
    pactl = work / "bin/pactl"
    pactl.write_text('#!/bin/sh\ncase "$1" in subscribe) exec /usr/bin/sleep 600;; *) exit 1;; esac\n')
    pactl.chmod(0o700)
    (cfg / "theme.toml").write_bytes((ROOT / "config/theme.toml").read_bytes())
    plain = (ROOT / "config/style.css").read_text()
    (cfg / "style.css").write_text(plain + MARKERS)
    (work / "typed").touch()
    (work / "recorder.mode").write_text("ok")

    node = blur["find_non_nvidia_render_node"]()
    require(node, "no non-NVIDIA render node")
    bus = f"unix:path={rt}/bus"
    env = dict(PATH=str(work / "bin"), HOME=str(home), TMPDIR=str(work), LANG="C.UTF-8", TZ="UTC0",
               XDG_RUNTIME_DIR=str(rt), XDG_DATA_HOME=str(work / "data"), XDG_DATA_DIRS=str(work / "shared"),
               XDG_CONFIG_HOME=str(work / "config"), XDG_CONFIG_DIRS=str(work / "config"),
               XDG_CACHE_HOME=str(work / "cache"), XDG_STATE_HOME=str(work / "state"),
               RUSTI_CONFIG_DIR=str(cfg), RUSTI_CONTROL_SOCKET=str(rt / "ctl"), RUSTI_RENDERER="cairo",
               RUSTI_BACKLIGHT_ROOT=str(work / "light"), GDK_BACKEND="wayland", GTK_A11Y="none",
               WLR_BACKENDS="headless", WLR_LIBINPUT_NO_DEVICES="1", WLR_RENDER_DRM_DEVICE=str(node),
               DBUS_SESSION_BUS_ADDRESS=bus, DBUS_SYSTEM_BUS_ADDRESS=bus)

    def start(name, *args):
        with (work / name).open("wb") as log:
            child = sp.Popen(args, env=env, cwd=work, stdin=sp.DEVNULL, stdout=log, stderr=log, umask=0o022)
        cleanup.callback(stop, child)
        return child

    def run(*args, ok=True):
        result = sp.run(args, env=env, cwd=work, stdin=sp.DEVNULL, capture_output=True, timeout=6)
        require((result.returncode == 0) == ok, f"{Path(args[0]).name} {args[1:]}: {result.returncode} {result.stderr}")
        return result.stdout if ok else result.stderr

    (work / "bus.conf").write_text(f'''<busconfig><type>session</type><listen>{bus}</listen>
<auth>EXTERNAL</auth><policy context="default"><allow send_destination="*"/>
<allow receive_sender="*"/><allow own="*"/></policy></busconfig>''')
    dbus = start("bus.log", "/usr/bin/dbus-daemon", "--nofork", "--config-file=bus.conf")
    until((rt / "bus").is_socket, "private bus")
    peer(rt / "bus", dbus)
    start("files.log", "/usr/bin/python3", "-B", "-c", FILES)
    until((work / "files-ready").is_file, "private file manager")
    # Compositor layer animations stay on: a fading card must not reach the picture.
    (work / "umbriel.toml").write_text('''[general]
autostart = []
xwayland = false
show_cheatsheet = false
[output.HEADLESS-1]
mode = "1920x1080@60"
scale = 1.0
[animation.layers]
enabled = true
''')
    compositor = start("umbriel.log", "/usr/bin/umbriel", "-c", work / "umbriel.toml")
    ipc = until(lambda: next(rt.glob("umbriel-wayland-*.sock"), None), "private Umbriel")
    display = ipc.stem.removeprefix("umbriel-")
    peer(ipc, compositor)
    peer(rt / display, compositor)
    env.update(UMBRIEL_SOCKET=str(ipc), WAYLAND_DISPLAY=display)

    def launch(name, pid_namespace=True):
        # No host /run, home, devices or network. The crash check needs a visible recorder
        # that outlives rustid, so that run keeps the host's process namespace.
        isolation = (["--unshare-all", "--as-pid-1", "--die-with-parent"] if pid_namespace else
                     ["--unshare-user", "--unshare-ipc", "--unshare-net", "--unshare-uts"])
        child = start(name, "/usr/bin/bwrap", *isolation,
                      "--ro-bind", "/usr", "/usr", "--ro-bind", "/etc/fonts", "/etc/fonts",
                      "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib", "/lib64",
                      "--symlink", "usr/bin", "/bin", "--dev", "/dev", "--proc", "/proc",
                      "--bind", work, work, "--ro-bind", BIN / "rustid", "/rustid", "/rustid")
        until((rt / "ctl").is_socket, "sandboxed rustid")
        return child, peer(rt / "ctl", child, sandbox=True)

    def configure(text, css=plain + MARKERS):
        (cfg / "config.toml").write_text("[bar]\nwidth = 36\n[capture]\n" + text)
        (cfg / "style.css").write_text(css)
        run(BIN / "rustictl", "reload")

    configured = "[bar]\nwidth = 36\n[capture]\ncard_timeout_ms = 60000\n"
    (cfg / "config.toml").write_text(configured)
    # Left by a killed daemon, in use by another one, a link, and the session script's own file.
    stale, used, link, foreign = (rt / name for name in (
        "rusti-card.stale.png", "rusti-card.used.png", "rusti-card.link.png", "rusti-shot.live"))
    for file in (stale, used, foreign):
        file.write_text("image")
    link.symlink_to(foreign)
    with used.open() as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        daemon, pid = launch("rustid.log")
        until(lambda: not stale.exists(), "stale image removed on start")
        time.sleep(.2)
        require(used.exists() and link.is_symlink() and foreign.exists(), "removed a file it does not own")
    for file in (used, link, foreign):
        file.unlink()
    app = start("window.log", "/usr/bin/python3", "-I", "-c", WINDOW)
    replies = []

    def capture(action, ok=True):
        peer(rt / display, compositor)
        replies.append(run(BIN / "rustictl", "capture", action, ok=ok))
        replies.append(run(BIN / "rustictl", "status", "--json"))
        return replies[-2]

    def grab():
        raw = run("/usr/bin/grim", "-t", "ppm", "-o", "HEADLESS-1", "-")
        return Image.open(io.BytesIO(raw)).convert("RGB")

    def card():
        found = [l for l in json.loads(run("/usr/bin/umbriel", "layers", "--json"))
                 if l["mapped"] and l["namespace"] == "rusti-capture"]
        require(len(found) <= 1, "two capture cards")
        return found[0] if found else None

    def frame():
        def placed():
            # GTK can map its initial 200 px surface one frame before the final size.
            layer = card()
            return layer and (layer["x"] + layer["w"], layer["y"] + layer["h"]) == (
                SIZE[0] - 16, SIZE[1] - 16) and tuple(layer[k] for k in "xywh")
        x, y, w, h = until(placed, "capture card at the bottom right")
        return grab().crop((x, y, x + w, y + h)), None, x, y

    def boxes(color):
        image = mask(frame()[0], color)
        rows = bands(image.getprojection()[1])
        if not rows:
            return []
        top, bottom = rows[-1]
        return [(l, top, r, bottom) for l, r in bands(image.crop((0, top, image.width, bottom)).getprojection()[0])]

    def buttons(count):
        def settled():
            # The first and last glyph-free edges of each button, separated by the 6 px gap.
            found = boxes(ACTION)
            return found if len(found) == count and not animating() else None
        return until(settled, f"{count} actions")

    def animating():
        first = frame()[0]
        time.sleep(.06)
        return first.tobytes() != frame()[0].tobytes()

    def press(box):
        _, _, x, y = frame()
        l, t, r, b = box
        click(pointer, frame, x + (l + r) // 2, y + (t + b) // 2)

    def move(x, y):
        pointer._wire(5, 1, pointer._args(pointer._now(), x, y, *SIZE))
        pointer._wire(5, 4)

    def private():
        return [file for name in ("card", "thumb", "shot") for file in sorted(rt.glob(f"rusti-{name}.*"))]

    def clipboard():
        kind, _, data = (work / "clipboard").read_bytes().partition(b"\n")
        return kind.decode(), data

    def dismissed():
        until(lambda: not card(), "card dismissal")
        until(lambda: not private(), "temporary files removed")

    def close(postponed=False):
        press(until(lambda: boxes(CLOSE), "close button")[0])
        if postponed:
            # Another card follows at once.
            until(lambda: not private(), "temporary files removed")
        else:
            dismissed()
        move(960, 300)

    def problem():
        until(lambda: mask(frame()[0], PROBLEM).histogram()[255] > 60, "problem card")

    def clean(data):
        image = Image.open(io.BytesIO(data)).convert("RGB")
        require(mask(image, CARD).getbbox() is None, "card in the picture")
        # Compare with the real background, including the compositor's rounded
        # corners. Counting distinct colors misidentified antialiasing as a card.
        if image.size == SIZE:
            area = (SIZE[0] - 340, SIZE[1] - 320, *SIZE)
            actual, expected = image.crop(area), before.crop(area)
        else:
            actual, expected = image, before.crop((200, 700, 500, 900))
        require(actual.size == expected.size and actual.tobytes() == expected.tobytes(),
                "trace of a fading card in the picture")
        return image

    def snapshot(name):
        frame()
        time.sleep(.4)
        image = grab()
        layer = card()
        crop = image.crop((layer["x"] - 24, layer["y"] - 24, *SIZE))
        crop.save(shots / f"capture-{name}.png")

    until(lambda: any(l["namespace"] == "rusti-bar" and l["w"] == 36
                      for l in json.loads(run("/usr/bin/umbriel", "layers", "--json"))), "36 px bar")
    pointer = blur["VirtualPointer"](rt, display, compositor.pid, *SIZE)
    cleanup.callback(pointer.close)
    move(960, 300)
    until(lambda: mask(grab(), (192, 48, 32)).getbbox(), "test window")
    time.sleep(.6)

    def children():
        # As PID 1 of its namespace, rustid inherits dead grandchildren that init would reap.
        rows = [p.read_text().rsplit(")", 1) for p in Path("/proc").glob("[0-9]*/stat") if p.exists()]
        return sorted(name.split("(", 1)[1] for name, rest in rows
                      if rest.split()[1] == str(pid) and rest.split()[0] != "Z")

    idle = children()
    before = grab()

    # Copy first, then a card that leaves the keyboard with the application.
    capture("screen")
    until(card, "screenshot card")
    first, = private()
    kind, data = clipboard()
    require(kind == "image/png" and data == first.read_bytes(), "clipboard is not the capture")
    require(first.stat().st_mode & 0o777 == 0o600, "temporary image mode")
    shot = clean(data)
    middle = (100, 200, 1900, 900)
    require(shot.size == SIZE and shot.crop(middle).tobytes() == before.crop(middle).tobytes(), "wrong picture")
    buttons(1)
    with keyboard(work, env, compositor, run) as key:
        key(30)
        until(lambda: (work / "typed").read_text() == "a", "keyboard stays with the application")
        key(1)
    require(card(), "Escape reached the card")
    # The visible card is absent from later pictures, also while the compositor fades it out.
    for _ in range(4):
        old = private()
        capture("screen")
        until(lambda: private() != old and len(private()) == 1 and card(), "replacement card")
        clean(clipboard()[1])
    print("Screenshot: clipboard equals the capture, focus kept, card replaced and never in the picture: OK")

    kept, copied = private(), clipboard()
    selections = work / "slurp.log"
    (work / "bin/rustictl").symlink_to(BIN / "rustictl")

    def session_action(name, ok=True, **extra):
        script = dict(env, PATH=f"{work}/bin:/usr/bin", RUSTI_SESSION="1", **extra)
        result = sp.run([ROOT / "session/rusti-session-action", name], env=script, cwd=work,
                        stdin=sp.DEVNULL, capture_output=True, timeout=10)
        require((result.returncode == 0) == ok, f"session action: {result.returncode} {result.stderr}")

    (work / "slurp.answer").write_text("wait")
    capture("region")
    until((work / "selecting").exists, "selection")
    until(lambda: not card(), "card hidden during the selection")
    require(b"already in progress" in capture("screen", ok=False), "parallel capture accepted")
    session_action("region", ok=False)
    require(selections.read_text().splitlines() == ["wait"], "busy shell led to a second selection")
    (work / "slurp.release").touch()
    until(card, "card restored after cancel")
    require(clipboard() == copied and private() == kept, "cancel changed the clipboard or the first image")
    for answer in ("garbage", "9000,9000 20x20"):
        (work / "slurp.answer").write_text(answer)
        capture("region")
        problem()
        require(clipboard() == copied and not private(), f"failed capture left traces: {answer}")
        close()
    (work / "slurp.answer").write_text("200,700 300x200")
    capture("region")
    until(card, "region card")
    require(clean(clipboard()[1]).size == (300, 200), "region size")
    print("Region: cancel restores the earlier card, failures leave the clipboard alone: OK")

    # An older rustid: real answers, except that it does not know the capture request.
    unknown = []

    class Old(socketserver.StreamRequestHandler):
        def handle(self):
            line = self.rfile.readline()
            if b'"capture"' in line:
                unknown.append(line)
                line = b'{"cmd":"unheard-of"}\n'
            with socket.socket(socket.AF_UNIX) as real:
                real.settimeout(3)
                real.connect(str(rt / "ctl"))
                real.sendall(line)
                with real.makefile("rb") as reply:
                    self.wfile.write(reply.readline())

    close()
    with socketserver.UnixStreamServer(str(rt / "old"), Old) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        for name, size in (("region", (300, 200)), ("screenshot", SIZE)):
            (work / "clipboard").unlink()
            session_action(name, RUSTI_CONTROL_SOCKET=str(rt / "old"))
            require(clean(clipboard()[1]).size == size, "older rustid broke the screenshot key")
        server.shutdown()
    require(len(unknown) == 2 and not card() and not private(), "not asked first, or fallback left a card or file")
    session_action("region")
    until(card, "card through the session action")
    print("Session action: falls back for an older rustid only, never opens a second selection: OK")

    # Occupy every name of the next seconds.
    folder = home / "Pictures/Screenshots"
    folder.mkdir(parents=True)
    close()
    taken = [folder / time.strftime("Screenshot_%Y-%m-%d_%H-%M-%S.png", time.gmtime(time.time() + n)) for n in range(5)]
    for file in taken:
        file.write_text("keep")
    capture("region")
    save, = buttons(1)
    press(save)
    saved = until(lambda: next((f for f in folder.iterdir() if f not in taken and f.stat().st_size), None), "saved file")
    until(lambda: boxes(ACTION)[0][3] and saved.read_bytes() == clipboard()[1], "saved content")
    require(all(f.read_text() == "keep" for f in taken) and saved.name.endswith("_2.png"), "overwritten file")
    require(saved.stat().st_mode & 0o777 == 0o644 and len(list(folder.iterdir())) == 6, "saved mode or duplicate")
    time.sleep(.3)
    press(buttons(1)[0])
    require(until(lambda: (work / "shown").exists() and (work / "shown").read_text(), "folder request") ==
            saved.as_uri(), "wrong folder request")
    dismissed()
    require(len(list(folder.iterdir())) == 6, "Show saved again")
    move(960, 300)
    print("Save: one umask-correct file, no overwrite, confirmation and Show in folder: OK")

    configure("card_timeout_ms = 1500\n")
    capture("screen")
    until(card, "short card")
    shown = time.monotonic()
    dismissed()
    require(time.monotonic() - shown > 1, "card closed early")
    capture("screen")
    layer = until(card, "hovered card")
    move(layer["x"] + 40, layer["y"] + 60)
    time.sleep(3)
    require(card() and private(), "hover did not pause the timeout")
    move(960, 300)
    dismissed()
    (work / "clipboard").unlink()
    configure("card_timeout_ms = 0\n")
    capture("screen")
    until((work / "clipboard").exists, "copy without a card")
    until(lambda: not private(), "copy-only cleanup")
    time.sleep(.3)
    require(not card(), "card despite card_timeout_ms = 0")
    clean(clipboard()[1])
    print("Timeout: expiry, hover pause, copy-only mode and removed temporary files: OK")

    configure('card_timeout_ms = 60000\neditor = ["missing-editor"]\nocr = ["read-text", "-l", "eng"]\n')
    capture("screen")
    _, ocr = buttons(2)
    image = clipboard()
    (work / "ocr.answer").write_text(" \n")
    press(ocr)
    time.sleep(.6)
    require(clipboard() == image, "empty text replaced the clipboard")
    (work / "ocr.answer").write_text("Private words\n")
    press(ocr)
    until(lambda: clipboard() == ("text/plain", b"Private words"), "recognized text")
    configure('card_timeout_ms = 60000\neditor = ["paint", "--filename"]\nocr = ["read-text", "-l", "eng"]\n')
    capture("screen")
    _, edit, _ = buttons(3)
    files, image = set(folder.iterdir()), clipboard()[1]
    press(edit)
    argv, path = json.loads(until(lambda: (work / "edited").exists() and (work / "edited").read_text(), "editor"))
    path = Path(path)
    dismissed()
    require(argv == ["--filename"] and set(folder.iterdir()) - files == {path}, "editor argv or saved file")
    require(path.read_bytes() == image, "editor got a different image")
    (work / "editor.release").touch()
    until(lambda: (work / "edited").read_text() == "done", "in-place edit")
    require(path.read_bytes() == image + b"edited", "in-place edit lost")
    move(960, 300)
    print("Edit and Copy text: only when installed, literal argv, saved first so in-place edits stay: OK")

    def log():
        file = work / "recorder.log"
        return file.read_text().splitlines() if file.exists() else []

    def indicator():
        return mask(grab().crop((0, 0, 36, SIZE[1])), RECORDING).getbbox()

    def recording():
        def ready():
            file = work / "recorder.pid"
            return file.exists() and file.read_text()
        until(ready, "recorder process")
        box = until(indicator, "recording indicator")
        bar, = [l for l in json.loads(run("/usr/bin/umbriel", "layers", "--json")) if l["namespace"] == "rusti-bar"]
        require(bar["w"] == bar["exclusive_zone"] == 36, "indicator widened the bar")
        (work / "recorder.pid").unlink()
        return box

    def finished(args):
        until(lambda: log()[-2:] == ["SIGINT", "done"], "SIGINT and finalisation")
        argv = json.loads(log()[-3])
        file = Path(argv.pop())
        require(argv == [*args, "-v", "no", "-o"], f"recorder argv: {argv}")
        require(file.parent == videos and file.read_bytes() == b"frames finalised", "unfinished recording")
        until(lambda: not indicator(), "indicator removed")
        return file

    videos = home / "Videos/Recordings"
    configure("card_timeout_ms = 60000\n")
    require(b"no recording" in capture("record-stop", ok=False), "stop without a recording")
    capture("screen")
    until(card, "card before the recording")
    capture("record-screen")
    recording()
    until(lambda: not card() and not private(), "older card out of the video")
    capture("record-stop")
    require(b"already being saved" in capture("record-stop", ok=False), "second stop")
    file = finished(["-w", "HEADLESS-1"])
    (work / "shown").unlink()
    press(buttons(1)[0])
    require(until(lambda: (work / "shown").exists() and (work / "shown").read_text(), "folder") == file.as_uri(),
            "wrong recording folder")
    dismissed()
    # The same key toggles, for either target.
    (work / "slurp.answer").write_text("200,700 300x200")
    configure("card_timeout_ms = 60000\naudio = true\n")
    capture("record-region")
    recording()
    capture("record-screen")
    finished(["-w", "region", "-region", "300x200+200+700", "-a", "default_output"])
    close()
    configure("card_timeout_ms = 60000\n")
    capture("record-screen")
    recording()
    time.sleep(.4)
    l, t, r, b = indicator()
    click(pointer, lambda: (grab().crop((0, 0, 36, SIZE[1])), None, 0, 0), (l + r) // 2, (t + b) // 2)
    finished(["-w", "HEADLESS-1"])
    close()
    require(len(list(videos.iterdir())) == 3, "unexpected recordings")
    print("Recording: argv, 36 px indicator, record-stop, toggle, click, SIGINT and finalised files: OK")

    # A recording result and a screenshot must not push each other off the screen.
    def shows(file):
        (work / "shown").unlink(missing_ok=True)
        press(buttons(1)[0])
        require(until(lambda: (work / "shown").exists() and (work / "shown").read_text(), "folder") ==
                file.as_uri(), "not the recording's card")
        dismissed()
        move(960, 300)

    capture("record-screen")
    recording()
    capture("screen")
    until(card, "screenshot card while recording")
    image = private()
    capture("record-stop")
    file = finished(["-w", "HEADLESS-1"])
    time.sleep(.4)
    require(card() and image and private() == image, "finished recording removed the unsaved screenshot")
    close(postponed=True)
    until(card, "postponed recording card")
    # The recording card is on the screen now: a screenshot takes its place, then it returns.
    capture("screen")
    until(private, "screenshot over the recording card")
    buttons(1)
    close(postponed=True)
    shows(file)
    capture("record-screen")
    recording()
    (work / "slurp.release").unlink()
    (work / "slurp.answer").write_text("wait")
    capture("region")
    until((work / "selecting").exists, "selection while recording")
    capture("record-stop")
    file = finished(["-w", "HEADLESS-1"])
    time.sleep(.4)
    require(not card(), "recording card during a selection")
    (work / "slurp.release").touch()
    shows(file)
    # Two requests at once start one recording and stop it again.
    toggles = [sp.Popen([BIN / "rustictl", "capture", "record-screen"], env=env, stdout=sp.DEVNULL) for _ in range(2)]
    require([toggle.wait(timeout=5) for toggle in toggles] == [0, 0], "simultaneous requests")
    until(card, "result of the short recording")
    require(b"no recording" in capture("record-stop", ok=False) and not indicator(), "second recorder left running")
    close()
    (work / "recorder.pid").unlink(missing_ok=True)
    for file in videos.iterdir():
        file.unlink()
    print("Both: a finished recording waits for screenshots and selections, double requests toggle: OK")

    (work / "recorder.mode").write_text("fail")
    capture("record-screen")
    problem()
    until(lambda: not indicator(), "indicator after failure")
    require(not list(videos.iterdir()) and not boxes(ACTION), "empty file or action after failure")
    close()
    tool = work / "bin/gpu-screen-recorder"
    hidden = tool.rename(work / "bin/hidden")
    require(b"gpu-screen-recorder is not installed" in capture("record-screen", ok=False), "missing recorder")
    problem()
    close()
    hidden.rename(tool)
    (work / "recorder.mode").write_text("hang")
    capture("record-screen")
    recording()
    capture("record-stop")
    until(lambda: log()[-1] == "SIGINT", "ignored stop signal")
    until(lambda: card(), "killed recorder", seconds=13)
    problem()
    buttons(1)
    close()
    print("Recording failures: early exit, missing recorder and a hanging recorder are reported: OK")

    # Everything has ended: nothing may keep running or stay behind.
    until(lambda: children() == idle, "helper processes to end")
    require(not private(), "temporary files left")

    if shots:
        (work / "recorder.mode").write_text("ok")
        (work / "ocr.answer").write_text("Private words\n")
        configure('card_timeout_ms = 60000\neditor = ["paint"]\nocr = ["read-text", "-l", "eng"]\n', css=plain)
        capture("screen")
        snapshot("screenshot")
        (work / "slurp.answer").write_text("700,500 500x300")
        capture("region")
        time.sleep(.5)
        snapshot("region")
        layer = frame()
        pointer.click(layer[2] + 40, layer[3] + layer[0].height - 24)
        time.sleep(.6)
        snapshot("saved")
        capture("record-screen")
        time.sleep(.6)
        grab().crop((0, SIZE[1] - 260, 160, SIZE[1])).resize((640, 1040), Image.NEAREST).save(shots / "capture-bar.png")
        capture("record-stop")
        snapshot("recording")
        (work / "recorder.mode").write_text("fail")
        capture("record-screen")
        time.sleep(.6)
        snapshot("problem")
        (work / "recorder.mode").write_text("ok")
        print(f"Screenshots: {shots}")

    # Quit with an unsaved image and a running recording.
    (work / "recorder.mode").write_text("ok")
    (work / "recorder.pid").unlink(missing_ok=True)
    configure("card_timeout_ms = 60000\n")
    capture("record-screen")
    recording()
    capture("screen")
    until(lambda: card() and private(), "card while recording")
    run(BIN / "rustictl", "quit")
    require(daemon.wait(timeout=8) == 0, "unclean quit")
    # rustid was PID 1 of its namespace: nothing survives it, so the file must be final already.
    require(log()[-2:] == ["SIGINT", "done"] and
            Path(json.loads(log()[-3])[-1]).read_bytes() == b"frames finalised", "quit cut off the recording")
    require(not private() and not (rt / "ctl").exists(), "files left after quit")
    print("Quit: recording finalised first, no recorder and no temporary files left: OK")

    # A killed daemon cannot clean up. The recorder still gets its stop signal.
    daemon, pid = launch("crash.log", pid_namespace=False)
    capture("record-screen")
    recording()
    os.kill(pid, signal.SIGKILL)
    until(lambda: log()[-2:] == ["SIGINT", "done"], "recorder outlived a killed rustid")
    print("Crash: SIGKILL of rustid stops and finalises the recording: OK")

    output = (work / "rustid.log").read_bytes() + (work / "crash.log").read_bytes()
    for secret in (b"Screenshot_", b"Recording_", b"rusti-shot", b"rusti-thumb", b"Private words",
                   b"PRIVATE_RECORDER_OUTPUT", b"200,700", b"/Pictures", b"/Videos"):
        require(secret not in output, f"{secret} in the log")
        require(all(secret not in reply for reply in replies), f"{secret} in a reply or status")
    # The private bus has no desktop portal; GTK then asks the file manager directly.
    diagnostics = [line for line in (work / "rustid.log").read_bytes().splitlines()
                   if re.search(rb"Gtk-WARNING|Gtk-CRITICAL|Gdk-|GLib-|panicked at", line)
                   and b"OpenURI portal: 0" not in line]
    require(not diagnostics, f"GTK or runtime diagnostic in private daemon: {diagnostics}")
    require(app.poll() is None, "test window died")
    print("Privacy: no file names, text or geometry in status, errors or logs: OK")


def interrupted(*_):
    raise SystemExit("interrupted")


if __name__ == "__main__":
    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupted)
    target = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else None
    if target:
        target.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="cap-", dir=os.environ.get("TMPDIR")) as tmp, ExitStack() as cleanup:
        root = Path(tmp).resolve()
        try:
            check(root, cleanup, target)
        except BaseException:
            for name in ("rustid.log", "crash.log", "recorder.log"):
                if (root / name).exists():
                    print(f"--- {name}\n{(root / name).read_text(errors='replace')[-2500:]}", file=sys.stderr)
            raise
    print("Capture: private headless desktop: OK (a real GPU recording was NOT tested)")
