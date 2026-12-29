#!/usr/bin/python3
"""Check Ember Slim geometry, input and live layout changes on private Umbriel."""

import argparse
import json
from pathlib import Path
import re
import runpy
import shutil
import signal
import subprocess as sp
import tempfile
import time
import tomllib

from PIL import Image, ImageChops

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/release"
geometry = runpy.run_path(str(ROOT / "scripts/check-geometry-motion.py"))
require = geometry["require"]
until = geometry["until"]
APPS_HEIGHT = 263  # one window row, named tools and a separate row of tray icons

# A solid surface behind the bar makes transparent margins measurable. A
# negative zone extends the probe through the reserved area on all four sides.
PROBE = """
import gi
gi.require_version("Gtk", "3.0")
gi.require_version("GtkLayerShell", "0.1")
from gi.repository import Gtk, Gdk, GtkLayerShell as Layer
w = Gtk.Window()
Layer.init_for_window(w)
Layer.set_namespace(w, "ember-probe")
Layer.set_layer(w, Layer.Layer.BOTTOM)
Layer.set_exclusive_zone(w, -1)
for edge in [Layer.Edge.TOP, Layer.Edge.BOTTOM, Layer.Edge.LEFT, Layer.Edge.RIGHT]:
    Layer.set_anchor(w, edge, True)
css = Gtk.CssProvider()
css.load_from_data(b"window { background: #bad6e8; }")
w.get_style_context().add_provider(css, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)
w.add_events(Gdk.EventMask.BUTTON_PRESS_MASK)
w.connect("button-press-event", lambda _, e: print(int(e.x), int(e.y), flush=True))
w.show_all()
Gtk.main()
"""


GAME = """
import gi
from pathlib import Path
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk, Gdk, GLib
w = Gtk.Window(title="Rusti fullscreen fixture")
css = Gtk.CssProvider()
css.load_from_data(b"window { background: #394b2f; }")
w.get_style_context().add_provider(css, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)
w.set_default_size(700, 500)
w.add_events(Gdk.EventMask.BUTTON_PRESS_MASK | Gdk.EventMask.KEY_PRESS_MASK)
w.connect("button-press-event", lambda w, e: print("click", int(e.x), int(e.y), flush=True))
w.connect("key-press-event", lambda w, e: print("key", e.keyval, flush=True))
w.connect("window-state-event", lambda w, e: print("fullscreen",
          bool(e.new_window_state & Gdk.WindowState.FULLSCREEN), flush=True))
w.show_all()
def toggle():
    if Path("rename").exists():
        w.set_title("Rusti renamed fixture")
        Path("rename").unlink()
    if Path("leave").exists():
        w.unfullscreen()
        return False
    if Path("enter").exists():
        Path("enter").unlink()
        w.fullscreen()
    return True
GLib.timeout_add(25, toggle)
Gtk.main()
"""


def visible_band(background, shot):
    # Ignore faint compositor shadows and isolated antialiasing pixels.
    diff = ImageChops.difference(background, shot)
    red, green, blue = diff.split()
    mask = ImageChops.lighter(ImageChops.lighter(red, green), blue)
    width, height = mask.size
    rows = [y for y in range(height)
            if sum(mask.crop((0, y, width, y+1)).histogram()[48:]) >= 12]
    require(rows, "no visible bar pixels")
    return rows[0], rows[-1] + 1


def check(work, evidence, children, reduced, narrow, hidpi, calm, frames, auto_hide):
    for name in ("home", "config/rusti", "cache", "data/applications", "share", "state", "bin", "rt"):
        (work / name).mkdir(mode=0o700, parents=True)
    rt = work / "rt"
    cfg = work / "config/rusti"
    source = ROOT / "config"
    plain = (source / "config.toml").read_text()
    require(not (calm and reduced), "choose one motion preference")
    if calm:
        plain = plain.replace("intensity = 100", "intensity = 30")
        require(tomllib.loads(plain)["animations"]["intensity"] == 30, "calm motion fixture")
    if frames:
        require(not narrow and not hidpi, "frame check expects standard output")
        plain = plain.replace("duration_ms = 150", "duration_ms = 170")
    if reduced:
        plain = plain.replace("[animations]\nenabled = true", "[animations]\nenabled = false")
        require(not tomllib.loads(plain)["animations"]["enabled"], "reduced motion fixture")
    dev = tomllib.loads((source / "dev-umbriel.toml").read_text())
    require(dev["general"]["autostart"] == [] and not dev["general"]["xwayland"]
            and "include" not in dev, "unsafe development compositor config")
    require(not tomllib.loads(plain).get("widgets"), "unexpected external widgets")
    terminal = runpy.run_path(str(ROOT / "scripts/check-agents.py"))["terminal"]
    events = work / "home/events"
    events.write_text(json.dumps({"channel": None, "seq": 0, "terminals":
                                  [terminal(t, "working") for t in ("t1", "t2", "t3")]}) + "\n")
    source_agent = work / "bin/herdr-core"
    source_agent.write_text('#!/bin/sh\nexec /usr/bin/tail -n +1 -s 0.1 -f "$HOME/events"\n')
    source_agent.chmod(0o700)
    plain += f'\n[agents]\ncommand = ["{source_agent}", "events", "--json"]\nnotify = false\n'
    for name in ("style.css", "theme.toml"):
        shutil.copyfile(source / name, cfg / name)
    # Tag the actual destination page, not just the shared popup window.
    shortcuts = (("settings", 54, "#1afa97"), ("displays", 141, "#fe4a92"),
                 ("session", 228, "#16bdfa"))
    with (cfg / "style.css").open("a") as style:
        style.write("\n.ember-spaces-detail button.active:focus .ember-space-index "
                    "{ box-shadow: inset 0 0 0 5px #aef633; }\n")
        for page, _, color in (*shortcuts, ("monitor", 260, "#fba919")):
            style.write(f"\n.rusti-control-center .cc-{page}-page .cc-back "
                        f"{{ box-shadow: inset 0 0 0 5px {color}; }}\n")
    for name in ("icons", "glib-2.0", "mime", "glycin-loaders"):
        (work / "share" / name).symlink_to(Path("/usr/share") / name)
    (work / "data/applications/foot.desktop").write_text(
        "[Desktop Entry]\nType=Application\nName=Terminal\nExec=true\nIcon=utilities-terminal\n")
    if narrow:
        icons = ["folder", "media-playback-start", "edit-copy", "edit-undo",
                 "system-search", "camera-photo", "user-trash", "preferences-system"]
        pins = ["foot"]
        for i, icon in enumerate(icons):
            app = f"test{i}"
            pins.append(app)
            (work / f"data/applications/{app}.desktop").write_text(
                f"[Desktop Entry]\nType=Application\nName=App {i}\nExec=true\nIcon={icon}-symbolic\n")
        plain = re.sub(r"(?m)^pinned = .*", "pinned = " + json.dumps(pins), plain)
    light = work / "light" / "test-panel"
    light.mkdir(parents=True)
    (light / "brightness").write_text("60")
    (light / "max_brightness").write_text("100")
    for name in ("pactl", "pw-dump", "wpctl", "brightnessctl", "nmcli", "systemd-inhibit"):
        stub = work / "bin" / name
        stub.write_text("""#!/bin/sh
case "$1" in
    subscribe) exec sleep 300 ;;
    --format=json)
        if [ "$3" = sinks ]; then
            echo '[{"name":"stub","description":"Test","mute":false,"volume":{"mono":{"value":32768,"value_percent":"50%"}}}]'
        else echo '[]'; fi ;;
    set-sink-volume) echo "$3" >> "$HOME/volume" ;;
    get-default-sink) echo stub ;;
    get-source-mute) echo 'Mute: no' ;;
    *) exit 1 ;;
esac
""")
        stub.chmod(0o700)

    stream = work / "test-pipewire.json"
    stream.write_text("[]\n")
    (work / "bin/pw-dump").write_text(
        '#!/bin/sh\nexec tail -n +1 -s .05 -f "$TMPDIR/test-pipewire.json"\n')

    node = geometry["find_non_nvidia_render_node"]()
    require(node, "no suitable render node")
    address = f"unix:path={rt}/bus"
    env = dict(PATH=f"{work}/bin:{BIN}:/usr/bin", LANG="C.UTF-8", HOME=str(work / "home"),
               TMPDIR=str(work), XDG_RUNTIME_DIR=str(rt), XDG_DATA_HOME=str(work / "data"),
               XDG_CONFIG_HOME=str(work / "config"), XDG_CACHE_HOME=str(work / "cache"),
               XDG_STATE_HOME=str(work / "state"), XDG_DATA_DIRS=str(work / "share"),
               DBUS_SYSTEM_BUS_ADDRESS=address, DBUS_SESSION_BUS_ADDRESS=address,
               RUSTI_CONTROL_SOCKET=str(rt / "ctl"), RUSTI_CONFIG_DIR=str(cfg),
               RUSTI_BACKLIGHT_ROOT=str(light.parent),
               RUSTI_RENDERER="cairo", GTK_A11Y="none", NO_AT_BRIDGE="1", GDK_BACKEND="wayland",
               WLR_BACKENDS="headless", WLR_LIBINPUT_NO_DEVICES="1", WLR_RENDER_DRM_DEVICE=str(node))

    def start(name, *args):
        with (evidence / f"{name}.log").open("wb") as log:
            proc = sp.Popen(args, cwd=work, env=env, stdin=sp.DEVNULL, stdout=log, stderr=log)
        children.append(proc)
        return proc

    def run(*args):
        return sp.check_output(args, cwd=work, env=env, stdin=sp.DEVNULL, timeout=6)

    def layout(value, overlay=False):
        head, section = plain.split("[bar]\n", 1)
        body, tail = section.split("\n[", 1)
        body = re.sub(r"(?m)^[ \t]*layout[ \t]*=.*$", "", body)
        if overlay:
            body = "auto_hide = true\n" + body
        text = f'{head}[bar]\nlayout = "{value}"\n{body}\n[{tail}'
        bar = tomllib.loads(text)["bar"]
        require(bar["width"] == 36 and bar["layout"] == value, "invalid test config")
        (cfg / "next").write_text(text)
        (cfg / "next").replace(cfg / "config.toml")
        (evidence / f"{value}.toml").write_text(text)

    layout("ember-slim")
    (work / "bus.conf").write_text(f"""<busconfig><type>session</type><listen>{address}</listen>
<auth>EXTERNAL</auth><policy context="default"><allow send_destination="*"/>
<allow receive_sender="*"/><allow own="*"/></policy></busconfig>""")
    start("bus", "dbus-daemon", "--nofork", "--config-file=bus.conf")
    until(lambda: (rt / "bus").is_socket(), "private bus")
    env["XDG_SESSION_ID"] = "ember-test"
    logind = work / "test-logind"
    runpy.run_path(str(ROOT / "scripts/check-osd-rapid.py"))["write_mock_logind_script"](logind)
    start("logind", logind, address, light.parent, work / "light-ready")
    until((work / "light-ready").exists, "private brightness service")
    spec = source / "dev-umbriel.toml"
    if narrow or hidpi:
        content = spec.read_text()
        spec = work / "output.toml"
        mode = 'mode = "1920x1080@60"\nscale = 2.0' if hidpi else 'mode = "800x1080@60"'
        spec.write_text(content + '\n[output.HEADLESS-1]\n' + mode + '\n')
    # Match the installed shortcut without changing any live key bindings.
    bindings = spec.read_text().replace('"Alt+Shift+Space"', '"Mod+Space"')
    spec = work / "shortcut.toml"
    spec.write_text(bindings)
    compositor = start("umbriel", "umbriel", "-c", spec)
    sock = until(lambda: next((s for s in rt.glob("umbriel-wayland-*.sock") if s.is_socket()), None),
                 "private Umbriel IPC", seconds=25)
    display = sock.stem.removeprefix("umbriel-")
    env.update(UMBRIEL_SOCKET=str(sock), WAYLAND_DISPLAY=display)
    outputs = json.loads(run("umbriel", "outputs", "--json"))
    require(len(outputs) == 1 and outputs[0]["name"].startswith("HEADLESS-"), "unexpected output")
    size = outputs[0].get("logical_size") or outputs[0]
    width, height = size["width"], size["height"]
    require(not narrow or width == 800, "narrow output not applied")
    require(not hidpi or (width, height, outputs[0]["scale"]) == (960, 540, 2), "HiDPI not applied")
    pointer = geometry["VirtualPointer"](rt, display, compositor.pid, width, height)
    try:
        def layers(namespace):
            return [layer for layer in json.loads(run("umbriel", "layers", "--json"))
                    if layer["mapped"] and layer["namespace"] == namespace]

        def capture(tag):
            path = evidence / f"{tag}.png"
            run("grim", "-s", "1", "-o", outputs[0]["name"], path)
            image = Image.open(path).convert("RGB")
            require(image.size == (width, height), "unexpected capture dimensions")
            return image

        def through(x, y):
            log = evidence / "probe.log"
            offset = log.stat().st_size
            pointer.click(x, y)
            def received():
                for line in log.read_text()[offset:].splitlines():
                    px, py = map(int, line.split())
                    if abs(px-x) <= 1 and abs(py-y) <= 1:
                        return True
                return False
            until(received, f"click-through at {x},{y}", seconds=2)

        start("probe", "/usr/bin/python3", "-I", "-c", PROBE)
        until(lambda: layers("ember-probe"), "background probe")
        through(width // 2, height - 5)
        background = capture("background")
        daemon = start("rustid", BIN / "rustid")
        until(lambda: (rt / "ctl").is_socket() and layers("rusti-bar"), "initial rusti-bar")
        player_process = start("mpris", "/usr/bin/python3", "-I", ROOT / "scripts/mock-tray-mpris.py",
                               "--ready-file", work / "ready")
        until(lambda: (work / "ready").exists(), "private tray and player", seconds=12)
        cc = runpy.run_path(str(ROOT / "scripts/check-control-center.py"))
        cc["peer"](sock, compositor)
        cc["peer"](rt / "ctl", daemon)

        def player(prop):
            return run("gdbus", "call", "--session", "--dest", "org.mpris.MediaPlayer2.rusti_test",
                       "--object-path", "/org/mpris/MediaPlayer2", "--method",
                       "org.freedesktop.DBus.Properties.Get", "org.mpris.MediaPlayer2.Player", prop)

        metadata = player("Metadata")
        (evidence / "metadata.txt").write_bytes(metadata)
        require(b"Midnight Architecture" in metadata, "missing mock track")

        def segments(image):
            # Scan a row just below the top edge, above all glyphs.
            line = ImageChops.difference(background, image).crop((0, height-49, width, height-48))
            on = [max(line.getpixel((x, 0))) > 60 for x in range(width)]
            edges = [i for i in range(1, width) if on[i] != on[i-1]]
            return [(x, y) for x, y in zip(edges[::2], edges[1::2]) if y-x > 27]

        def move(x, y):
            pointer._wire(5, 1, pointer._args(pointer._now(), x, y, width, height))
            pointer._wire(5, 4)
            pointer.roundtrip()

        def sharing(active):
            graph = [
                {"type": "PipeWire:Interface:Node", "id": 41,
                 "info": {"state": "running", "props": {
                     "media.class": "Video/Source", "media.role": "Screen"}}},
                {"type": "PipeWire:Interface:Link", "id": 42,
                 "info": {"state": "active", "output-node-id": 41}},
            ] if active else [{"id": 41, "info": None}, {"id": 42, "info": None}]
            with stream.open("a") as out:
                print(json.dumps(graph, indent=2), file=out)
            until(lambda: json.loads(run(BIN / "rustictl", "status", "--json"))
                  ["desktop"]["calendar_private"] == active, "test screen sharing")

        def check_glyphs(cards, rest):
            # The grid is a dark glyph on an opaque accent. Track that glyph,
            # separately from the highlight, instead of timing a single frame.
            x, y = cards[0][0]+19, height-32
            def offset(img):
                require(segments(img) == cards and visible_band(background, img)
                        == (height-54, height-10), "feedback moved a card")
                pixels = [v for u in range(-10, 11) for v in range(-13, 14)
                          if max(img.getpixel((x+u, y+v))) < 105]
                require(45 < len(pixels) < 310, "launcher glyph lost contrast")
                return sum(pixels) / len(pixels)

            base = offset(rest)
            move(x, y)
            time.sleep(.24)
            lifted = offset(capture("grid-hover"))
            pointer._wire(5, 2, pointer._args(pointer._now(), 272, 1))
            pointer._wire(5, 4)
            pointer.roundtrip()
            try:
                time.sleep(.12)
                pressed = offset(capture("grid-press"))
            finally:
                move(90, 86)
                pointer._wire(5, 2, pointer._args(pointer._now(), 272, 0))
                pointer._wire(5, 4)
                pointer.roundtrip()
            time.sleep(.26)
            settled = offset(capture("grid-rest"))
            require(abs(settled-base) < .3, "glyph did not settle")
            if reduced:
                require(max(abs(lifted-base), abs(pressed-base)) < .3,
                        "glyph moved with animations disabled")
            elif calm:
                require(abs(lifted-base) <= 1.5 and abs(pressed-base) <= 1.5, "excessive glyph motion")
            else:
                require(1 < base-lifted < 4 and 2 < pressed-lifted < 6,
                        f"unexpected lift or press: {base}, {lifted}, {pressed}")
            print("Grid hover, press, contrast and return passed", flush=True)

        def check_agents(cards):
            def counts():
                return json.loads(run(BIN / "rustictl", "status", "--json"))["agents"]

            def status(state, seq):
                data = {"status": {"state": state, "app": "claude"}, "records": {},
                        "reported": True, "status_ms": int(time.time()*1000)}
                params = {"type": "status", "terminal": "t1", "data": data, "seq": seq}
                with events.open("a") as out:
                    out.write(json.dumps({"jsonrpc": "2.0", "method": "event", "params": params}) + "\n")
                until(lambda: counts()[state] == (3 if state == "working" else 1), f"agent {state}")

            def colors(tag):
                time.sleep(.25)
                img = capture(tag)
                require(segments(img) == cards and visible_band(background, img)
                        == (height-54, height-10), "agent state resized a card")
                left, right = cards[1]
                crop = img.crop((left, height-54, right, height-10))
                # Downsampling a HiDPI icon to logical pixels blends its edges.
                tolerance = 14 if hidpi else 0
                return {color: sum(n for n, rgb in crop.getcolors(10000)
                                   if max(abs(x-y) for x, y in zip(rgb, color)) <= tolerance)
                        for color in (warning, critical)}

            theme = tomllib.loads((cfg / "theme.toml").read_text())
            warning, critical = (tuple(bytes.fromhex(theme[k].removeprefix("#")))
                                 for k in ("warning", "error"))
            require(counts()["working"] == 3, "private agent source offline")
            status("blocked", 1)
            require(colors("agents-waiting").get(warning, 0) >= 4, "no waiting indicator")
            run(BIN / "rustictl", "focus", "on", "--minutes", "25")
            require(colors("agents-focus").get(warning, 0) >= 4, "focus hid the waiting indicator")
            run(BIN / "rustictl", "focus", "off")
            status("error", 2)
            require(colors("agents-error").get(critical, 0) >= 4, "no error indicator")
            status("working", 3)
            working = colors("agents-working")
            require(not any(working.values()), "stale agent alert")
            print("Agent waiting, focus, error and normal state passed", flush=True)

        def check_fullscreen(key, game):

            def window():
                return next((w for w in json.loads(run("umbriel", "windows", "--json"))
                             if w["pid"] == game.pid), None)

            def received(value):
                return value in (evidence / "game.log").read_text().splitlines()

            def released():
                bars = layers("rusti-bar")
                return bool(bars) and all(b["h"] <= 70 and b["keyboard_interactivity"] == "none" for b in bars)

            until(window, "private game window")
            time.sleep(.6)
            key(45)
            until(lambda: received("key 120"), "game received initial x")
            # Keep focus on the same window when its title changes in Desk.
            run(BIN / "rustictl", "toggle", "control-center")
            until(lambda: layers("rusti-popup"), "Control Center")
            time.sleep(.42)
            key(64)
            until(lambda: not layers("rusti-popup") and layers("rusti-bar")[0]["focused"], "F6")
            key(102)
            key(28)
            time.sleep(.5)
            for _ in range(4):  # History → Collapse → Search → Desk → first window
                key(15)
            time.sleep(.2)
            capture("title-before")
            (work / "rename").touch()
            until(lambda: b"Rusti renamed fixture" in run("umbriel", "windows", "--json"), "window rename")
            time.sleep(.3)
            capture("title-after")
            key(28)
            until(released, "Desk row keeps keyboard focus through rename")
            print("Keyboard on renamed Desk row passed", flush=True)
            time.sleep(.5)
            apps = segments(capture("game-and-dock"))
            require(len(apps) == 5, "card detection in front of game")
            pointer.click(apps[2][0]+24, height-32)
            until(lambda: layers("rusti-bar")[0]["h"] == height, "open player")
            time.sleep(.48)
            (work / "enter").touch()
            until(lambda: window()["fullscreen"] and received("fullscreen True"), "enter native fullscreen")
            # A request is acknowledged before the compositor has resized
            # the window. Require input release promptly, without a rescue
            # click, then hit the bottom edge once the game has painted it.
            until(lambda: all(b["keyboard_interactivity"] == "none" for b in layers("rusti-bar")),
                  "keyboard release on fullscreen entry", seconds=.4, poll=.01)
            key(21)
            until(lambda: capture("fullscreen").getpixel((width//2, height-5)) == (57, 75, 47),
                  "game surface reached bottom edge", seconds=1)
            pointer.click(width//2, height-5)
            until(lambda: received("key 121"), "first key in fullscreen")
            # During the compositor's resize animation, the local coordinate
            # at the physical bottom edge can differ by several pixels.
            until(lambda: any(line.startswith("click ") and int(line.split()[-1]) >= height-54
                              for line in (evidence / "game.log").read_text().splitlines()),
                  "first bottom click in fullscreen")
            (work / "leave").touch()
            until(lambda: not window()["fullscreen"], "exit fullscreen")
            until(lambda: layers("rusti-bar") and released(), "no stale player after fullscreen")
            key(30)
            until(lambda: received("key 97"), "first key after fullscreen")
            print("Fullscreen, first key and click, and return without Escape passed", flush=True)

        def check_cards(rest, returned=False):
            cards = segments(rest)
            require(len(cards) == 5, f"expected apps, spaces, music, monitor and controls: {cards}")
            require(abs(cards[0][0]+cards[-1][1]-width) <= 1, "dock is not centered")
            # Find the straight edges midway up the card. Scan in from the
            # two gaps to avoid the rounded corners and interior glyphs.
            line = ImageChops.difference(background, rest)
            def edge(x, direction):
                return next(x + direction*i for i in range(24)
                            if max(line.getpixel((x + direction*i, height-32))) >= 48)
            left = edge((cards[0][1] + cards[1][0])//2, 1)
            right = edge((cards[1][1] + cards[2][0])//2, -1)
            span = right - left + 1
            require(abs(span-88) <= 1, f"unexpected workspace indicator width: {span}")
            print(f"Workspace indicator width: {span}", flush=True)
            through(cards[0][1]+7, height-32)
            def wait_for_surface(opened):
                # Wait for the compositor to acknowledge the input before
                # measuring animation timing on a busy test machine.
                def ready():
                    bars = layers("rusti-bar")
                    return len(bars) == 1 and (bars[0]["h"] == height if opened
                                               else bars[0]["h"] <= 70)
                until(ready, "expanded surface" if opened else "resting surface")

            with cc["keyboard"](work, env, compositor, run) as key:
                if returned:
                    pointer.click(cards[0][0]+24, height-32)
                    wait_for_surface(True)
                    time.sleep(.5)
                    img = capture("returned-desk")
                    bar, = layers("rusti-bar")
                    require(bar["exclusive_zone"] == 54, "reopened Desk changed reservation")
                    require(visible_band(background, img) == (height-10-APPS_HEIGHT, height-10), "returned Desk")
                    key(1)
                    wait_for_surface(False)
                    through(90, 86)
                    time.sleep(.2)
                    closed = capture("returned-closed")
                    require(segments(closed) == cards and visible_band(background, closed)
                            == (height-54, height-10), "wrong geometry after returning to Ember")
                    require(layers("rusti-bar")[0]["keyboard_interactivity"] == "none", "stale focus")
                    through(width//2, height-5)
                    through((cards[0][1]+cards[1][0])//2, height-32)
                    print("Desk is usable after layout change, Escape and click-through passed", flush=True)
                    return

                check_glyphs(cards, rest)
                check_agents(cards)
                # Repeated press at the original position, including after
                # the surface height changes and the compact face disappears.
                x, y = cards[3][0]+24, height-32
                pointer.click(x, y, .006)
                # A round trip through the layer inspector can exceed
                # the double-press window under load. Keep the pair together.
                time.sleep(.05)
                pointer.click(x, y, .006)
                move(90, 86)
                time.sleep(.16)
                wait_for_surface(False)
                time.sleep(.09)
                bar, = layers("rusti-bar")
                require(bar["exclusive_zone"] == 54 and bar["keyboard_interactivity"] == "none"
                        and segments(capture("monitor-reverse")) == cards, "fast reversal")
                through(x, height-5)
                print("Second monitor press reversed opening and released input", flush=True)

                if frames:
                    import io
                    top = height-410
                    bg = background.crop((0, top, width, height))
                    box = (width//2+140, 0, width, 410)
                    images = []
                    began = time.monotonic()
                    pointer.click(cards[0][0]+24, y, .006)
                    while time.monotonic()-began < .56:
                        raw = run("grim", "-s", "1", "-t", "ppm", "-g", f"0,{top} {width}x410", "-")
                        images.append((round((time.monotonic()-began)*1000), raw))
                    samples = []
                    for ms, raw in images:
                        im = Image.open(io.BytesIO(raw)).convert("RGB")
                        a, b = visible_band(bg, im)
                        n, m = visible_band(bg.crop(box), im.crop(box))
                        samples.append(dict(ms=ms, height=b-a, gap=410-b, neighbor=m-n))
                    (evidence/"motion.json").write_text(json.dumps(samples, indent=2))
                    heights = [s["height"] for s in samples]
                    steps = len(set(heights)-{44, APPS_HEIGHT})
                    print("Desk intermediate heights:", steps, heights, flush=True)
                    require(heights[-1] == APPS_HEIGHT and all(a-b <= 1 for a, b in zip(heights, heights[1:])),
                            "Desk height regressed")
                    require(all(s["gap"] == 10 and s["neighbor"] == 44 for s in samples),
                            "baseline or neighbor changed mid-animation")
                    require(steps == 0 if calm or reduced else steps >= 8, "wrong number of Desk steps")
                    pointer.click(90, 86)
                    wait_for_surface(False)
                    time.sleep(.15)
                def active_spaces():
                    return [ws["id"] for ws in json.loads(run("umbriel", "workspaces", "--json"))
                            if ws["active"]]

                active = active_spaces()
                move(cards[1][0]+24, height-32)
                time.sleep(.08)
                pointer._wire(5, 3, pointer._args(pointer._now(), 0, 15*256))
                pointer._wire(5, 4)
                time.sleep(.25)
                require(active and active_spaces() == active, "wheel over Spaces switched workspace")
                if narrow:
                    left, right = cards[0]
                    require(right-left >= 110, "missing room for a pinned app and fixed search")
                    region = (left+55, height-46, right-37, height-18)
                    search_box = (right-29, height-44, right-5, height-20)
                    move(90, 86)
                    time.sleep(.15)
                    initial = capture("pins-start")
                    before = initial.crop(region)
                    move(left+65, height-32)
                    time.sleep(.08)
                    pointer._wire(5, 3, pointer._args(pointer._now(), 0, 15*256))
                    pointer._wire(5, 4)
                    move(90, 86)
                    time.sleep(.3)
                    scrolled = capture("pins-scrolled")
                    after = scrolled.crop(region)
                    require(not ImageChops.difference(initial.crop(search_box),
                            scrolled.crop(search_box)).getbbox(), "magnifier moved with app strip")
                    require(ImageChops.difference(before, after).getbbox() is not None and
                            active_spaces() == active, "overflowing app strip did not scroll")
                    print("App strip scroll passed", flush=True)
                for y, expected in ((height-52, b"Paused"), (height-12, b"Playing")):
                    pointer.click(cards[2][1]-50, y)
                    until(lambda: expected in player("PlaybackStatus"), "outer playback hit area")
                print("Spaces wheel and both edges of Play/Pause passed", flush=True)

                for i, (name, h) in enumerate([("desk", APPS_HEIGHT), ("spaces", 379), ("music", 257),
                                              ("monitor", 376), ("system", 419)]):
                    pointer.click(cards[i][0]+24, height-32)
                    wait_for_surface(True)
                    move(90, 86)
                    time.sleep(.12 if reduced else .48)
                    img = capture(name)
                    require(visible_band(background, img) == (height-10-h, height-10), f"{name} shape")
                    spans = segments(img)
                    # Expansion puts text across the scan line. Measure only
                    # the outer compact card on the opposite end of the row.
                    left, right = spans[0 if i >= 3 else -1]
                    box = (left+4, 0, right-4, height)
                    require(visible_band(background.crop(box), img.crop(box))
                            == (height-54, height-10), f"neighbor shrank beside {name}")
                    bar, = layers("rusti-bar")
                    require(bar["exclusive_zone"] == 54, f"{name} moved windows")
                    if i == 1:
                        key(15)
                        time.sleep(.15)
                        require(cc["marker_box"](capture("spaces-mouse-tab"), "#aef633") is not None,
                                "Tab did not select the active workspace")
                        key(1)
                        wait_for_surface(False)
                        require(layers("rusti-bar")[0]["focused"], "workspace lost dock focus")
                        key(1)
                    elif i == 2:
                        key(1)  # Escape, only on the private seat
                    else:
                        pointer.click(90, 86)
                    wait_for_surface(False)
                    time.sleep(.08)
                    shot = capture(name+"-close")
                    require(segments(shot) == cards, f"{name} failed to return to rest")
                    bar, = layers("rusti-bar")
                    require(bar["h"] <= 70 and bar["keyboard_interactivity"] == "none", f"{name} kept focus")
                    through(90, 86)
                    print(f"{name} opened to {h} and closed, keyboard and pointer released", flush=True)

                pointer.click(cards[2][0]+24, height-32)
                wait_for_surface(True)
                time.sleep(.05)
                pointer.click(90, 86)
                wait_for_surface(False)
                time.sleep(.08)
                require(segments(capture("interrupted")) == cards, "interrupt left stale geometry")
                def attached(name):
                    wait_for_surface(True)
                    move(90, 86)
                    time.sleep(.15 if reduced else .48)
                    panel, = layers("rusti-popup")
                    require(set(panel["anchor"]) == {"bottom", "right"}
                            and panel["y"] >= 0 and panel["y"]+panel["h"] == height-10,
                            f"{name} lost the dock baseline: {panel}")
                    require(0 <= panel["x"] <= width-panel["w"], f"{name} offscreen")
                    image = capture(name)
                    require(visible_band(background, image) == (panel["y"], height-10),
                            f"{name} does not fill the card")
                    # The card must reach the bottom on the same row as its
                    # neighbors. Check the actual silhouette, not only Wayland.
                    line = ImageChops.difference(background, image)
                    right = panel["x"] + panel["w"]
                    require(all(max(line.getpixel((x, height-28))) >= 40
                                for x in range(panel["x"]+6, right-6)),
                            f"{name} split into two surfaces")
                    require(max(line.getpixel((right+4, height-30))) < 50,
                            f"unexpected card to the right of {name}")
                    return panel

                pointer.click(cards[-1][1]-22, height-32)
                until(lambda: layers("rusti-popup"), "calendar")
                if not (reduced or calm):
                    early = capture("calendar-growing")
                popup = attached("calendar")
                if not (reduced or calm):
                    require(visible_band(background, early)[0] > popup["y"],
                            "calendar appeared at its final size")
                pointer.click(90, 86)
                until(lambda: not layers("rusti-popup"), "calendar dismissal")
                wait_for_surface(False)
                require(segments(capture("calendar-closed")) == cards, "calendar failed to retract")
                through(popup["x"]+25, popup["y"]+50)

                def dock_keyboard():
                    move(90, 86)
                    run(BIN / "rustictl", "toggle", "control-center")
                    until(lambda: any(w["focused"] for w in layers("rusti-popup")),
                          "Control Center receives keyboard")
                    time.sleep(.45)
                    key(64)  # F6
                    until(lambda: not layers("rusti-popup") and layers("rusti-bar")[0]["focused"],
                          "F6 to the dock")

                def back_from_page(namespace):
                    until(lambda: any(w["focused"] for w in layers(namespace)), "focused " + namespace)
                    time.sleep(.45)
                    key(1)
                    until(lambda: not layers(namespace) and layers("rusti-bar")[0]["focused"],
                          "Escape back from " + namespace)
                    wait_for_surface(False)

                # Exercise a new handoff near the old visit's one-second
                # deadline. A stale timeout used to release the next F6.
                rounds = 3 if hidpi else 1
                for visit in range(rounds):
                    dock_keyboard()
                    key(107)  # End selects the clock.
                    for _ in range(2):
                        key(28)
                        back_from_page("rusti-popup")
                    key(1)
                    until(lambda: layers("rusti-bar")[0]["keyboard_interactivity"] == "none",
                          "second Escape after calendar")
                    if hidpi:
                        time.sleep(.01 * visit)
                print(f"Calendar: {2*rounds} round trips by keyboard, Escape releases focus", flush=True)

                def desk_from_keyboard():
                    key(28)
                    wait_for_surface(True)
                    time.sleep(.45)
                    require(not layers("rusti-popup") and not layers("rusti-launcher"),
                            "focus missed the Desk button")

                dock_keyboard()
                key(102)
                desk_from_keyboard()
                key(28)  # History
                back_from_page("rusti-popup")
                desk_from_keyboard()
                key(15)
                key(15)
                key(28)  # Search
                back_from_page("rusti-launcher")
                desk_from_keyboard()
                key(1)
                wait_for_surface(False)
                key(1)
                until(lambda: layers("rusti-bar")[0]["keyboard_interactivity"] == "none",
                      "second Escape after search")
                print("History and Search: Escape restores the Desk button", flush=True)

                def locked():
                    return json.loads(run(BIN / "rustictl", "status", "--json"))["dnd_active"]

                for during in ("card", "calendar"):
                    until(lambda: not locked(), "mock session unlocked")
                    if during == "card":
                        pointer.click(cards[1][0]+24, height-32)
                    else:
                        pointer.click(cards[-1][1]-22, height-32)
                        until(lambda: layers("rusti-popup"), "calendar before lock")
                    wait_for_surface(True)
                    time.sleep(.065)
                    (work / "locked").touch()
                    until(locked, "private login1 lock")
                    until(lambda: not layers("rusti-popup") and layers("rusti-bar")[0]["h"] <= 70
                          and layers("rusti-bar")[0]["keyboard_interactivity"] == "none",
                          "lock interrupted " + during, seconds=2)
                    (work / "locked").unlink()
                    until(lambda: not locked(), "private login1 unlock")
                    time.sleep(.35)
                    require(segments(capture("unlock-"+during)) == cards and not layers("rusti-popup"),
                            "stale " + during + " after unlock")
                print("Lock mid-transition: no card, popup or keyboard grab left", flush=True)

                pointer.click(cards[-1][1]-22, height-32)
                until(lambda: layers("rusti-popup"), "calendar before share")
                sharing(True)
                until(lambda: not layers("rusti-popup") and not layers("rusti-popup-backdrop"),
                      "dismiss on sharing")
                wait_for_surface(False)
                # The capture indicator moves the grid by half its own width.
                # Sample the actual row before using the resting coordinates again.
                time.sleep(.45)
                require(len(segments(capture("share-active"))) == len(cards)+1,
                        "missing capture card")
                sharing(False)
                until(lambda: segments(capture("share-closed")) == cards,
                      "resting positions after the capture indicator retracts")
                print("Sharing during calendar entry closes the panel and backdrop", flush=True)
                if not narrow and not hidpi:
                    pointer.click(cards[-1][1]-22, height-32)
                    until(lambda: layers("rusti-popup"), "calendar for one-click switch")
                    time.sleep(.48)
                    grid = segments(capture("before-switch"))[0][0]+20
                    pointer.click(grid, height-32)
                    until(lambda: not layers("rusti-popup"), "calendar to Desk")
                    time.sleep(.45)
                    require(visible_band(background, capture("after-switch")) == (height-10-APPS_HEIGHT, height-10),
                            "one click failed to switch directly to Desk")
                    require(not layers("rusti-popup-backdrop"), "backdrop after switch")
                    pointer.click(90, 86)
                    until(lambda: layers("rusti-bar")[0]["h"] <= 70, "rest after direct switch")
                    print("One click from calendar to Desk, no stale backdrop", flush=True)


                # Exercise the actual second-level buttons. Origins are
                # measured on the expanded card, never the old resting row.
                def open_nested(index, dx, dy):
                    pointer.click(cards[index][0]+24, height-32)
                    wait_for_surface(True)
                    move(90, 86)
                    time.sleep(.15 if reduced else .45)
                    line = ImageChops.difference(background, capture(f"origin-{index}"))
                    x = next(i for i in range(width)
                             if max(line.getpixel((i, height-185))) >= 48)
                    pointer.click(x+dx, height-dy)

                def test_typing(name, empty):
                    key(44)  # z should replace the long placeholder without a click.
                    time.sleep(.18)
                    entry = (86, 10, 390, 48)
                    typed = capture("typed-"+name).crop(bounds)
                    diff = ImageChops.difference(empty.crop(entry), typed.crop(entry)).getbbox()
                    require(diff and diff[2] - diff[0] > 100, f"first key lost via {name}")

                for origin, dy, tag in ((0, APPS_HEIGHT-57, "search"), (1, 145, "agents")):
                    open_nested(origin, 90, dy)
                    until(lambda: layers("rusti-launcher"), tag)
                    # Compare the same hover state even when there are six results.
                    move(4,4)
                    time.sleep(.16 if reduced else .50)
                    menu, = layers("rusti-launcher")
                    require(menu["focused"] and menu["y"]+menu["h"] == height-10
                            and menu["x"] >= 0 and menu["x"]+menu["w"] <= width,
                            f"undocked {tag}: {menu}")
                    opened = capture(tag)
                    if tag == "search":
                        expected_menu = menu
                        bounds = (menu["x"], menu["y"], menu["x"]+menu["w"], menu["y"]+menu["h"])
                        expected_pixels = opened.crop(bounds)
                        test_typing(tag, expected_pixels)
                    key(1)
                    until(lambda: not layers("rusti-launcher"), tag+" dismissal")
                    wait_for_surface(False)
                # Exercise the real keybinding, including the command dispatched
                # by the test compositor. Search must be on the same display
                # and the same dock surface as its in-card equivalent.
                actions = [("keyboard", lambda: key(57, super_key=True))]
                actions.append(("shortcut", lambda: pointer.click(cards[0][1]-16, height-32)))
                for name, activate in actions:
                    activate()
                    until(lambda: layers("rusti-launcher"), "search by "+name)
                    move(4,4)
                    time.sleep(.16 if reduced else .50)
                    menu, = layers("rusti-launcher")
                    require(menu["focused"] and all(menu[k] == expected_menu[k] for k in
                            ("anchor", "x", "y", "w", "h", "output", "keyboard_interactivity")),
                            f"search mismatch via {name}: {menu} vs {expected_menu}")
                    pixels = capture("search-"+name).crop(bounds)
                    diff = ImageChops.difference(expected_pixels,pixels)
                    # Allow caret blinking in the search entry.
                    require(not diff.crop((0,60,pixels.width,pixels.height)).getbbox(),
                            f"search results differ via {name}")
                    test_typing(name, pixels)
                    key(1)
                    until(lambda: not layers("rusti-launcher"), "search dismissal")
                    wait_for_surface(False)
                print("Search keyboard and dock geometry match", flush=True)
                pointer.click(cards[-1][0]+24,height-32,button=273)
                until(lambda: layers("rusti-popup"), "Control Center shortcut")
                attached("quick-shortcut")
                key(1)
                until(lambda: not layers("rusti-popup"), "Control Center shortcut dismissal")
                wait_for_surface(False)
                open_nested(4, 50, 43)
                until(lambda: layers("rusti-popup"), "More")
                attached("more")
                key(1)
                until(lambda: not layers("rusti-popup"), "More dismissal")
                wait_for_surface(False)
                for page, dx, color in shortcuts:
                    open_nested(4, dx, 111)
                    until(lambda: layers("rusti-popup"), "Quick controls to "+page)
                    attached(page)
                    require(cc["marker_box"](capture(page+"-page"), color) is not None,
                            "wrong page for "+page)
                    # Only inspect the session screen. Do not select any action.
                    pointer.click(3, height//2)
                    until(lambda: not layers("rusti-popup"), page+" dismissal")
                    wait_for_surface(False)
                open_nested(3, 260, 357)
                until(lambda: layers("rusti-popup"), "monitor details")
                time.sleep(.48)
                details, = layers("rusti-popup")
                require(details["y"]+details["h"] == height-10 and
                        cc["marker_box"](capture("monitor-details"), "#fba919") is not None,
                        "monitor details did not open on the dock")
                key(1)
                until(lambda: not layers("rusti-popup"), "monitor details dismissal")
                wait_for_surface(False)
                print("Direct Settings, Displays, Session and Monitor links passed", flush=True)
                open_nested(0, 250, APPS_HEIGHT-17)
                until(lambda: layers("rusti-popup"), "history")
                time.sleep(.16 if reduced else .48)
                history, = layers("rusti-popup")
                require(history["x"] < width//2 and history["y"]+history["h"] == height-10,
                        f"history detached from grid: {history}")
                capture("history")
                pointer.click(3, height//2)
                wait_for_surface(False)
                pointer.click(cards[0][0]+65, height-32, button=273)
                time.sleep(.4)
                require(visible_band(background, capture("app-menu"))[0] < height-95,
                        "app context menu not shown")
                pointer.click(90, 86)
                time.sleep(.25)
                require(segments(capture("after-context")) == cards, "context menu did not close")
                print("Search, Agents, More, history and context menu passed", flush=True)

                def current_bar():
                    bar, = layers("rusti-bar")
                    require(bar["exclusive_zone"] == 54, "unexpected space after focus change")
                    return bar

                # Hiding a tall surface must not reserve its full height or
                # leave a transparent hit target behind after remapping.
                pointer.click(cards[1][0]+24, height-32)
                wait_for_surface(True)
                time.sleep(.42)
                run(BIN / "rustictl", "toggle", "bar")
                until(lambda: not layers("rusti-bar"), "hide with a card open")
                through(width//2, height-10)
                key(57, super_key=True)
                until(lambda: layers("rusti-launcher"), "hidden dock launcher")
                palette, = layers("rusti-launcher")
                require(not palette["anchor"] and palette["focused"], "hidden dock stole search")
                key(1)
                until(lambda: not layers("rusti-launcher"), "standalone search dismissal")
                run(BIN / "rustictl", "toggle", "bar")
                wait_for_surface(False)
                require(current_bar()["keyboard_interactivity"] == "none", "remap held keyboard")
                through(width//2, height-5)
                through((cards[0][1]+cards[1][0])//2, height-32)
                through(3, height-32)
                require(segments(capture("after-hide")) == cards, "remap changed cards")

                for mixed in (False, True):
                    if not mixed:
                        pointer.click(cards[2][0]+24, height-32)
                        wait_for_surface(True)
                    run(BIN / "rustictl", "toggle", "control-center")
                    until(lambda: layers("rusti-popup"), "Control Center")
                    attached("full-controls")
                    key(64)  # F6 transfers focus to the dock.
                    until(lambda: not layers("rusti-popup") and current_bar()["focused"], "F6")
                    key(102)  # Home
                    key(28)   # Enter
                    wait_for_surface(True)
                    time.sleep(.42)
                    require(current_bar()["focused"], "card lost keyboard")
                    if mixed:
                        # Noninteractive title inside the expanded Desk card.
                        bounds = segments(capture("mixed"))
                        pointer.click(bounds[0][0]+35, height-APPS_HEIGHT+17)
                        time.sleep(.15)
                        require(current_bar()["focused"], "pointer broke Escape after F6")
                    else:
                        key(15)  # Tab through the panel
                    key(1)
                    wait_for_surface(False)
                    if not mixed:
                        require(current_bar()["focused"], "Escape should return to dock")
                        key(1)  # End F6 navigation.
                    until(lambda: current_bar()["keyboard_interactivity"] == "none", "focus release")
                    through(3, height-32)
                print("Hide, remap, Control Center, F6 and mixed pointer/Escape passed", flush=True)

                def focus_from_end(left):
                    run(BIN / "rustictl", "toggle", "control-center")
                    until(lambda: layers("rusti-popup"), "Control Center")
                    time.sleep(.42)
                    key(64)
                    until(lambda: not layers("rusti-popup") and current_bar()["focused"], "F6")
                    key(107)  # End
                    for _ in range(left):
                        key(105)
                    key(28)
                    wait_for_surface(True)
                    time.sleep(.48)

                def exit_card():
                    key(1)
                    wait_for_surface(False)
                    require(current_bar()["focused"], "first Escape did not return to dock")
                    key(1)
                    until(lambda: current_bar()["keyboard_interactivity"] == "none", "second Escape")

                focus_from_end(7)
                require(cc["marker_box"](capture("spaces-keyboard"), "#aef633") is not None,
                        "F6 did not select the active workspace")
                exit_card()
                focus_from_end(2)
                monitor = capture("monitor-keyboard")
                require(visible_band(background, monitor) == (height-386, height-10),
                        "monitor unreachable with F6")
                exit_card()
                focus_from_end(6)
                key(15)
                key(15)
                for expected in (b"Paused", b"Playing"):
                    key(28)
                    until(lambda: expected in player("PlaybackStatus"), "repeat Play/Pause")
                    require(current_bar()["focused"], "lost focus on player")
                key(15)
                key(28)
                until(lambda: b"Calm Telemetry" in player("Metadata"), "next track by Tab + Enter")
                exit_card()
                print("Repeated Play/Pause, Next and two Escapes passed", flush=True)

                focus_from_end(1)
                key(15)  # Mute, skipping the two unavailable radios.
                key(15)  # Volume
                key(106)
                volume = work / "home/volume"
                until(lambda: volume.exists() and "51%" in volume.read_text(), "volume via Right")
                key(15)  # Brightness
                key(105)
                until(lambda: (light / "brightness").read_text().strip() == "59", "brightness via Left")
                time.sleep(.15)
                capture("brightness-focused")
                key(15)  # Settings
                key(28)
                until(lambda: layers("rusti-popup"), "Settings via keyboard")
                time.sleep(.5)
                require(cc["marker_box"](capture("settings-keyboard"), shortcuts[0][2]) is not None,
                        "Settings was not reached by Tab and Enter")
                back_from_page("rusti-popup")
                key(1)
                until(lambda: current_bar()["keyboard_interactivity"] == "none", "settings F6 release")
                print("Keyboard volume, brightness, Settings and focus return passed", flush=True)
                game = start("game", "/usr/bin/python3", "-I", "-c", GAME)
                try:
                    check_fullscreen(key, game)
                finally:
                    geometry["stop"](game)
                    time.sleep(.5)

                pointer.click(cards[1][0]+20, height-32)
                time.sleep(.4)  # reload with a card open

        def check_overlay(key):
            def zone(expected):
                bars = layers("rusti-bar")
                return len(bars) == 1 and bars[0]["exclusive_zone"] == expected

            def hidden(tag):
                diff = ImageChops.difference(background, capture(tag))
                return all(hi < 5 for lo, hi in diff.crop((0, height-60, width, height)).getextrema())

            def wake():
                move(width//2, height-1)
                until(lambda: len(segments(capture("edge"))) == 5, "bottom edge")
                time.sleep(.2)
                return segments(capture("shown"))

            move(100, 100)
            until(lambda: zone(54), "default reservation")
            layout("ember-slim", True)
            run(BIN / "rustictl", "reload")
            until(lambda: zone(0), "overlay reservation")
            time.sleep(.6)
            require(len(segments(capture("starting"))) == 5, "overlay hid too soon")
            until(lambda: hidden("hidden"), "dock fade after inactivity", seconds=3)
            through(width//2, height-32)
            cards = wake()
            x = cards[1][0]+24
            move(x, height-32)
            time.sleep(2.4)
            require(segments(capture("hover")) == cards, "dock hid under pointer")
            pointer.click(x, height-32)
            move(90, 86)
            time.sleep(2.4)
            require(zone(0) and layers("rusti-bar")[0]["h"] == height and
                    visible_band(background, capture("held")) == (height-389, height-10),
                    "open Workspaces moved or disappeared")
            key(1)
            until(lambda: hidden("dismissed"), "idle after dismissal")
            key(57, super_key=True)
            until(lambda: layers("rusti-launcher"), "search from auto-hide")
            time.sleep(2.4)
            require(zone(0) and len(segments(capture("search-reveal"))) > 1, "search lost dock")
            key(1)
            until(lambda: not layers("rusti-launcher") and hidden("after-search"), "hide after search")
            run(BIN / "rustictl", "toggle", "control-center")
            until(lambda: any(w["focused"] for w in layers("rusti-popup")), "Control Center")
            time.sleep(.45)
            key(64)
            until(lambda: not layers("rusti-popup") and layers("rusti-bar")[0]["focused"], "F6")
            time.sleep(2.4)
            require(segments(capture("held-keyboard")) == cards, "F6 visit lost dock")
            key(1)
            run(BIN / "rustictl", "toggle", "bar")
            until(lambda: not layers("rusti-bar"), "manual hide")
            through(width//2, height-1)
            run(BIN / "rustictl", "toggle", "bar")
            until(lambda: zone(0), "overlay remap")
            move(90, 86)
            until(lambda: hidden("remapped"), "hide after remap")
            sharing(True)
            time.sleep(2.5)
            require(zone(0) and len(segments(capture("share-awake"))) == len(cards)+1,
                    "screen sharing did not keep capture indicator visible")
            sharing(False)
            until(lambda: hidden("share-dismissed"), "idle after screen sharing")
            print("Edge, hover, open cards, Super+Space, F6, remap and capture passed", flush=True)

            game = start("tile", "/usr/bin/python3", "-I", "-c", GAME)
            def window():
                return next((w for w in json.loads(run("umbriel", "windows", "--json"))
                             if w["pid"] == game.pid), None)

            def current():
                return next(ws["layout"] for ws in json.loads(run("umbriel", "workspaces", "--json"))
                            if ws["focused"])

            until(window, "private tile")
            time.sleep(.7)
            full = window()["h"]
            require(window()["y"]+full >= height-12, "tile still leaves room for dock")
            under = capture("under")
            move(width//2, height-1)
            time.sleep(.4)
            shown = capture("above")
            require(zone(0) and window()["h"] == full, "revealing dock resized tile")
            require(max(ImageChops.difference(under, shown).getpixel((width//2, height-44))) > 20,
                    "dock did not reappear above the tile")
            # Check each change on the collapsed dock before opening it again.
            # Ignore the app icons, desktop background and system readings.
            def workspace(tag):
                move(width//2, height-1)
                until(lambda: layers("rusti-bar")[0]["h"] <= 70, "rest before "+tag)
                time.sleep(.4)
                capture("compact-"+tag)
                pointer.click(x, height-32)
                until(lambda: layers("rusti-bar")[0]["h"] == height, "open layout controls")
                move(90, 86)
                time.sleep(.45)
                return capture(tag)

            view = workspace("tiled")
            diff = ImageChops.difference(under, view)
            # A focused tile changes its 2 px border when the dock takes
            # focus. Look for a continuous run of card pixels inside it.
            left = next(i for i in range(width-8)
                        if all(max(diff.getpixel((i+j, height-300))) >= 20 for j in range(8)))
            pointer.click(left+150, height-203)
            until(lambda: window()["floating"] and current() == "scrolling", "float one by ID")
            workspace("floating")
            pointer.click(left+150, height-203)
            until(lambda: not window()["floating"], "tile by ID")
            for dx, name in [(265, "stacking"), (119, "dwindle"), (192, "master"), (46, "scrolling")]:
                workspace("before-"+name)
                pointer.click(left+dx, height-251)
                until(lambda: current() == name, "select "+name)
            until(lambda: not window()["floating"], "tiling restored")
            # This fixture adds one 36 px app, shifting the centered opener by 18.
            bounds = (x+4, height-42, x+32, height-22)
            def symbol(tag):
                with Image.open(evidence / f"compact-{tag}.png") as shot:
                    return shot.crop(bounds).convert("L").point(lambda p: 255 if p > 120 else 0)
            tiled = symbol("tiled")
            for tag in ("floating", "before-dwindle", "before-master", "before-scrolling"):
                require(ImageChops.difference(tiled, symbol(tag)).getbbox(), "stale icon "+tag)
            move(90, 86)
            time.sleep(2.7)
            require(window()["h"] == full and zone(0), "mode change altered reservation")
            layout("ember-slim")
            run(BIN / "rustictl", "reload")
            until(lambda: zone(54) and window()["h"] == full-54, "restore fixed dock")
            print(f"Floating and stacking roundtrip, tile {full-54} → {full} px, no reflow", flush=True)
            geometry["stop"](game)

        failures = []
        if auto_hide:
            with cc["keyboard"](work, env, compositor, run) as key:
                check_overlay(key)
        for index, value in enumerate(() if auto_hide else ("ember-slim", "left", "ember-slim")):
            tag = f"{index}-{value}"
            if index:
                layout(value)
                run(BIN / "rustictl", "reload")
            # Keep GTK tooltips out of the measured area after a live switch.
            if index:
                time.sleep(.2)
                through(90, 86)
            zone = 36 if value == "left" else 54
            time.sleep(.6)
            bars = layers("rusti-bar")
            (evidence / f"{tag}.json").write_text(json.dumps(bars, indent=2))
            shot = capture(tag)
            try:
                require(len(bars) == 1, f"{tag}: expected one mapped bar, got {bars}")
                bar = bars[0]
                print(tag, bar, flush=True)
                require(bar["exclusive_zone"] == zone, f"expected exclusive zone {zone}, got {bar['exclusive_zone']}")
                if value == "left":
                    require((bar["x"], bar["y"], bar["w"], bar["h"]) == (0, 0, 36, height),
                            "left layout not restored")
                else:
                    top, bottom = visible_band(background, shot)
                    print(f"Visible height {bottom-top}, bottom gap {height-bottom}", flush=True)
                    require(bar["y"] <= top and bottom <= bar["y"] + bar["h"], "bar outside layer")
                    require((bottom-top, height-bottom) == (44, 10), "incorrect visible height or bottom gap")
                    through(width // 2, height - 5)
                    if bar["y"] < top - 4:
                        through(width // 2, top - 4)
                    check_cards(shot, returned=index == 2)
            except RuntimeError as error:
                print(f"{tag}: {error}", flush=True)
                failures.append(f"{tag}: {error}")
        if not (auto_hide or narrow or hidpi or reduced or failures):
            cards = segments(shot)
            cc["peer"](sock, compositor)
            require(env["WLR_BACKENDS"] == "headless" and sock.parent == rt, "private output fixture")
            run("umbriel", "output-create", "Assist", "1280x720@60")
            until(lambda: len(layers("rusti-bar")) == 2, "second dock")
            time.sleep(.65)
            monitors = json.loads(run("umbriel", "outputs", "--json"))
            require(any(m["name"] == "Assist" and m["position"] == {"x": width, "y": 0}
                        and not m["focused"] for m in monitors), "unfocused adjacent output")
            require(all(w["exclusive_zone"] == 54 for w in layers("rusti-bar")), "wrong reserve")
            pointer.width = width * 2

            def expanded(name):
                return any(w["output"] == name and w["h"] == height for w in layers("rusti-bar"))

            # Two open cards make "first expanded dock wins" observably wrong.
            pointer.click(cards[1][0]+24, height-32)
            until(lambda: expanded(outputs[0]["name"]), "first card")
            pointer.click(width+cards[0][0]+24, height-32)
            until(lambda: expanded("Assist"), "second card")
            time.sleep(.5)
            require(expanded(outputs[0]["name"]), "first card was dismissed")
            # Click inside the first shortcut, now next to Rusti Desk.
            # Both test outputs have the same size and modules. Use the
            # measured left edge on the first display as the local origin.
            probe = ImageChops.difference(background, Image.open(evidence/"returned-desk.png").convert("RGB"))
            start = next(x for x in range(width) if max(probe.getpixel((x,height-180))) >= 48)
            pointer.click(width+start+90, height-APPS_HEIGHT+57)
            until(lambda: layers("rusti-launcher"), "second monitor search")
            menu, = layers("rusti-launcher")
            require(menu["output"] == "Assist", "search attached to the wrong dock")
            run("umbriel", "msg", "output-disable", "Assist")
            pointer.width = width
            until(lambda: len(layers("rusti-bar")) == 1 and not layers("rusti-launcher")
                  and layers("rusti-bar")[0]["keyboard_interactivity"] == "none"
                  and layers("rusti-bar")[0]["h"] <= 70, "focus after disconnect")
            print("Two outputs: Search used its own dock and closed on disconnect", flush=True)
        run(BIN / "rustictl", "quit")
        require(daemon.wait(timeout=5) == 0, "daemon failed to exit")
        if reduced and not (auto_hide or narrow or hidpi or failures):
            # A fresh daemon on the private output, with a saved wallpaper
            # outside the configured collection. The setter must never run.
            wallpaper = work / "sample.png"
            Image.new("RGB", (32, 32), (32, 171, 146)).save(wallpaper)
            (work / "state/rusti").mkdir(exist_ok=True)
            usage = work / "state/rusti/launcher.json"
            usage.write_text(json.dumps([{}, str(wallpaper)]))
            marker = work / "setter-ran"
            plain = plain.replace("wallpaper_accents = false", "wallpaper_accents = true")
            plain = plain.replace("export_umbriel_colors = false", "export_umbriel_colors = true")
            plain = plain.replace("wallpaper_command = []",
                                  "wallpaper_command = " + json.dumps(["/usr/bin/touch", str(marker)]))
            plain = plain.replace('end = ["group:tray",', 'end = ["widget:updates","agents","caffeine","group:tray",')
            plain += '\n[widgets.updates]\nstream = true\ncommand = ["/usr/bin/sleep", "90"]\n'
            # The mock registers only once. Give the new watcher a live icon too.
            geometry["stop"](player_process)
            events.write_text(json.dumps({"channel": None, "seq": 0, "terminals":
                                          [terminal(f"t{i}", "working") for i in range(4)]}) + "\n")
            markers = {"widget-updates": "#72b302", "agents-btn": "#fa7653",
                       "caffeine-btn": "#dd51fa", "lid-awake-btn": "#4e95bf", "tray-btn": "#d91b31"}
            with (cfg / "style.css").open("a") as style:
                for name, color in markers.items():
                    style.write(f"\n.rusti-ember .ember-extras button.{name} "
                                f"{{ box-shadow: inset 0 0 0 3px {color}; }}\n")
            layout("ember-slim")
            daemon = start("login", BIN / "rustid")
            until(lambda: (rt / "ctl").is_socket() and layers("rusti-bar"), "fresh bar")
            cc["peer"](rt / "ctl", daemon)
            start("login-tray", "/usr/bin/python3", "-I", ROOT / "scripts/mock-tray-mpris.py",
                  "--ready-file", work / "login-tray-ready")
            until((work / "login-tray-ready").exists, "new tray registration", seconds=12)
            until(lambda: json.loads(run(BIN / "rustictl", "status", "--json"))["wallpaper_accent_active"],
                  "restored wallpaper accent")
            colors = cfg / "umbriel-colors.toml"
            restored = colors.read_bytes()
            run(BIN / "rustictl", "theme", "from-wallpaper", wallpaper)
            require(colors.read_bytes() == restored and not marker.exists(),
                    "login differed from applying the same accent or ran the setter")
            print("Startup accent matches manual choice without setting the wallpaper", flush=True)

            # No package tools or network. Both entry points must show
            # details even when the last check failed or returned zero.
            report = {"class": "new", "text": "74", "icon": "software-update-available-symbolic",
                      "panel": {"title": "System updates",
                                "sections": [{"title": "demo", "summary": "1 → 2"}]}}
            for tag in ("new", "ready", "unavailable", "drawer"):
                data = report if tag in ("new", "drawer") else {
                    "text": "0" if tag == "ready" else "?", "icon": report["icon"], "class": tag}
                run(BIN / "rustictl", "widget", "set", "updates", json.dumps(data))
                move(80, 60)
                time.sleep(.35)
                image = capture("updates-"+tag)
                require(visible_band(background, image) == (height-54, height-10), "updates resized dock")
                left, right = segments(image)[0]
                if tag == "drawer":
                    pointer.click(left+18, height-32)
                    time.sleep(.35)
                    drawer = capture("updates-tools")
                    boxes = {name: cc["marker_box"](drawer, color) for name, color in markers.items()}
                    require(all(boxes.values()), f"missing drawer controls: {boxes}")
                    tray = boxes.pop("tray-btn")
                    require(tray[3]-tray[1] >= 32 and tray[3] <= height-24, f"clipped tray: {tray}")
                    last = 0
                    for name, (l, t, r, b) in boxes.items():
                        require(l >= last and r-l >= 76 and b-t >= 36 and b < tray[1],
                                f"clipped or overlapping {name}: {boxes}, tray={tray}")
                        last = r
                    print("Full tool and tray bounds:", boxes, tray, flush=True)
                    l, t, r, b = boxes["widget-updates"]
                    pointer.click((l+r)//2, b-3)
                else:
                    pointer.click(right-54, height-32)
                until(lambda: len(layers("rusti-popup")) == 1, "update details via "+tag)
                time.sleep(.24)
                popup, = layers("rusti-popup")
                require(popup["w"] >= 500 and popup["y"]+popup["h"] == height-10,
                        "update table not attached to dock")
                capture("updates-details-"+tag)
                pointer.click(18, 30)
                until(lambda: not layers("rusti-popup") and not layers("rusti-popup-backdrop")
                      and layers("rusti-bar")[0]["h"] <= 70, "update dismissal")
            print("Update shortcut, zero, retry and pinned drawer control passed", flush=True)
            run(BIN / "rustictl", "quit")
            require(daemon.wait(timeout=5) == 0, "login daemon failed to exit")
        warnings = ("Gtk-WARNING", "Gdk-WARNING", "CRITICAL", "panicked at")
        log = (evidence / "rustid.log").read_text()
        if (evidence / "login.log").exists():
            log += (evidence / "login.log").read_text()
        require(not any(w in log for w in warnings), "warnings in daemon logs")
        require(not failures, "; ".join(failures))
    finally:
        pointer.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True, help="Parent directory for evidence")
    parser.add_argument("--calm", action="store_true", help="Exercise low-intensity fades")
    parser.add_argument("--frames", action="store_true", help="Measure the Desk curve at 170 ms")
    parser.add_argument("--reduced", action="store_true", help="Disable motion and check early geometry")
    parser.add_argument("--auto-hide", action="store_true", help="Check overlay input and window layouts")
    output = parser.add_mutually_exclusive_group()
    output.add_argument("--narrow", action="store_true", help="Use an 800 × 1080 logical output")
    output.add_argument("--hidpi", action="store_true", help="Use 1920 × 1080 at 200% scale")
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    evidence = Path(tempfile.mkdtemp(prefix="ember-", dir=args.output.resolve()))
    print(f"Evidence: {evidence}", flush=True)

    def interrupt(*_):
        raise SystemExit("interrupted")

    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupt)
    children = []
    # Keep socket paths short even with a deeply nested evidence directory.
    data = Path.home() / "Data/Work"
    with tempfile.TemporaryDirectory(prefix="em-", dir=data if data.is_dir() else None) as tmp:
        try:
            check(Path(tmp), evidence, children, args.reduced, args.narrow, args.hidpi, args.calm,
                  args.frames, args.auto_hide)
        finally:
            for proc in reversed(children):
                geometry["stop"](proc)
    print("Ember Slim and left reload checks passed")


if __name__ == "__main__":
    try:
        main()
    except RuntimeError as error:
        raise SystemExit(f"FAIL: {error}") from None
