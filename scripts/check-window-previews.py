"""Private Umbriel test. Run through check-geometry-motion.py --previews only."""
import io
import json
import os
import runpy
import signal
import time
from pathlib import Path

from PIL import Image, ImageChops

# Private login1 session with a request log in place of power actions.
LOGIN = """
from gi.repository import Gio, GLib
from pathlib import Path

import os
runtime = Path(os.environ["XDG_RUNTIME_DIR"])
assert runtime in (Path.cwd(), Path.cwd() / "runtime")
assert os.environ["DBUS_SYSTEM_BUS_ADDRESS"] == os.environ["DBUS_SESSION_BUS_ADDRESS"] == f"unix:path={runtime / 'bus'}"
bus = Gio.bus_get_sync(Gio.BusType.SYSTEM, None)
service = "org.freedesktop.login1"
root = "/org/freedesktop/login1"
session = root + "/session/test"
iface = service + ".Session"
api = Gio.DBusNodeInfo.new_for_xml('''<node>
  <interface name="org.freedesktop.login1.Manager">
    <method name="GetSession"><arg type="s" direction="in"/><arg type="o" direction="out"/></method>
    <method name="Reboot"><arg type="b" direction="in"/></method>
    <method name="PowerOff"><arg type="b" direction="in"/></method>
  </interface>
  <interface name="org.freedesktop.login1.Session">
    <property name="Active" type="b" access="read"/>
    <property name="LockedHint" type="b" access="read"/>
  </interface>
</node>''')
def get_session(conn, sender, path, interface, name, args, invocation):
    if name in ("Reboot", "PowerOff"):
        assert args.unpack() == (False,)
        with Path("power.requests").open("a") as out:
            print(name, file=out)
        invocation.return_value(GLib.Variant("()", ()))
        return
    assert name == "GetSession" and args.unpack() == ("test",)
    invocation.return_value(GLib.Variant("(o)", (session,)))

def status():
    return {"Active": not Path("inactive").exists(), "LockedHint": Path("locked").exists()}

last = status()
def update():
    global last
    if Path("login.stop").exists():
        raise SystemExit(0)
    now = status()
    if now != last:
        last = now
        changed = {k: GLib.Variant("b", v) for k, v in now.items()}
        bus.emit_signal(None, session, "org.freedesktop.DBus.Properties", "PropertiesChanged",
                        GLib.Variant("(sa{sv}as)", (iface, changed, [])))
    return True

bus.register_object(root, api.interfaces[0], get_session, None, None)
bus.register_object(session, api.interfaces[1], None, lambda *args: GLib.Variant("b", last[args[-1]]), None)
Gio.bus_own_name_on_connection(bus, service, Gio.BusNameOwnerFlags.NONE,
                               lambda *_: Path("login.ready").touch(), None)
GLib.timeout_add(20, update)
GLib.MainLoop().run()
"""

# Two ordinary Wayland clients share an app ID. No real user windows or data.
CLIENT = """
import gi, sys
gi.require_version("Gtk", "4.0")
from gi.repository import Gtk, Gdk, GLib
from pathlib import Path
app, title, initial = sys.argv[1:]
GLib.set_prgname(app)
Gtk.init()
window = Gtk.Window(title=title)
window.set_default_size(700, 490)
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8, halign=Gtk.Align.CENTER, valign=Gtk.Align.CENTER)
box.append(Gtk.Label(label="STUDIO    /    01", css_classes=["kicker"]))
box.append(Gtk.Label(label=title, css_classes=["headline"]))
window.set_child(box)
provider=Gtk.CssProvider()
Gtk.StyleContext.add_provider_for_display(Gdk.Display.get_default(),provider,650)
last=None
def update():
    global last
    name = "Twin" if Path("twins").exists() else title
    if window.get_title() != name:
        window.set_title(name)
    p=Path(title+'.color')
    color=p.read_text().strip() if p.exists() else initial
    if color and color != last:
        last=color
        provider.load_from_data(('window { background: '+color+'; color: white; } .kicker {letter-spacing: 8px; font-size: 19px;} .headline {font: bold 88px serif;}').encode())
    return True
update()
GLib.timeout_add(90,update)
window.present()
GLib.MainLoop().run()
"""

def check_startup(work, cfg_dir, start, binaries, ctl, until, require):
    """Run on the private unlocked seat, with a known idle PipeWire graph."""
    config = cfg_dir / "config.toml"
    original = config.read_bytes()
    rules = work / "state/rusti/desk-profiles.json"
    rules.parent.mkdir(mode=0o700, exist_ok=True)
    schedule = rules.with_name("reminders.json")
    inbox = rules.with_name("reminder-inbox.json")
    due = [[60, "Synthetic missed reminder"]]
    schedule.write_text(json.dumps(due))
    inbox.write_text("invalid")
    for path in (schedule, inbox):
        path.chmod(0o600)

    def report():
        return json.loads(ctl("status", "--json"))

    for kind in ("invalid", "permissions", "newer-config"):
        if kind == "newer-config":
            config.write_text("[dock]\nlive_previews = false\n[control_center]\nfuture_layout = true\n")
        else:
            rules.write_text("invalid" if kind == "invalid" else "[]")
            rules.chmod(0o644 if kind == "permissions" else 0o600)
        daemon = start("startup-" + kind, binaries / "rustid")
        until(lambda: (work / "runtime/ctl").is_socket(), "startup socket")
        until(lambda: report()["outputs"], "startup output")
        time.sleep(.5)
        state = report()
        desktop = state["desktop"]
        require(bool(state["last_error"]) == (kind == "newer-config"), kind + " diagnostic")
        require(desktop["profiles_error"] == (kind != "newer-config"), kind + " profile status")
        require(desktop["calendar_private"] and not desktop["window_previews_allowed"]
                and state["dnd_active"], kind + " startup privacy")
        if kind == "invalid":
            until(lambda: json.loads(schedule.read_text()) == [] and report()["notification_count"] == 1,
                  "delivery despite malformed inbox")
            require(json.loads(inbox.read_text()) == due and report()["notification_toasts"] == 0,
                    "private reminder delivered exactly once")
        else:
            require(state["notification_count"] == 0, "reminder repeated after restart")
        ctl("toggle", "overview", success=False)
        if kind == "newer-config":
            config.write_bytes(original)
            ctl("reload")
        else:
            rules.chmod(0o600)
            rules.write_text("[]")
            ctl("reload-profiles")
            rules.unlink()
        until(lambda: report()["desktop"]["window_previews_allowed"] and not report()["dnd_active"],
              kind + " privacy recovery")
        ctl("quit")
        require(daemon.wait(timeout=5) == 0, "private daemon exit")
    print("Invalid and unsafe profiles, incompatible configuration, reminder delivery and recovery OK")


def check(work, run, start, ctl, mapped, pointer, daemon, until, require, env, compositor):
    cc = runpy.run_path(str(Path(__file__).with_name("check-control-center.py")))
    stress = os.environ.get("RUSTI_PREVIEW_STRESS") == "1"
    recorder = os.environ.get("RUSTI_CHECK_RECORDER")
    shots = os.environ.get("RUSTI_CHECK_SHOTS")
    keyboard_env = dict(env, WAYLAND_DISPLAY=str(work / "runtime" / env["WAYLAND_DISPLAY"]))
    blue, pink, green = (57, 90, 199), (169, 57, 117), (18, 131, 115)

    def windows():
        return json.loads(run("umbriel", "windows", "--json"))

    def move(x, y):
        pointer._wire(5, 1, pointer._args(pointer._now(), x, y, pointer.width, pointer.height))
        pointer._wire(5, 4)
        pointer.roundtrip()

    def screen():
        return Image.open(io.BytesIO(run("grim", "-"))).convert("RGB")

    def snapshot(name, region):
        if shots:
            Path(shots).mkdir(exist_ok=True, parents=True)
            (Path(shots) / (name + ".png")).write_bytes(run("grim", "-g", region, "-"))

    def box(im, color):
        r, g, b = ImageChops.difference(im, Image.new("RGB", im.size, color)).split()
        mask = ImageChops.lighter(r, ImageChops.lighter(g, b)).point(lambda c: 255 if c <= 3 else 0)
        return mask.getbbox() if mask.histogram()[255] > 800 else None

    def displayed(*colors):
        im = screen()
        return all(box(im, c) for c in colors)

    def workers():
        count = 0
        for p in (Path("/proc") / str(daemon.pid) / "task").iterdir():
            try:
                count += (p / "comm").read_text().strip() == "rusti-preview"
            except FileNotFoundError:
                pass
        return count

    def permitted():
        return json.loads(ctl("status", "--json"))["desktop"]["window_previews_allowed"]

    def sharing(active):
        graph = [
            {"type": "PipeWire:Interface:Node", "id": 41,
             "info": {"state": "running", "props": {"media.class": "Video/Source", "media.role": "Screen"}}},
            {"type": "PipeWire:Interface:Link", "id": 42, "info": {"state": "active", "output-node-id": 41}},
        ] if active else [{"id": 41, "info": None}, {"id": 42, "info": None}]
        with (work / "test-pipewire.json").open("a") as out:
            print(json.dumps(graph, indent=2), file=out)
        until(lambda: json.loads(ctl("status", "--json"))["desktop"]["calendar_private"] == active,
              "PipeWire share state")

    def direct_recording(protected):
        # The private compositor has a single synthetic output. Never pass an
        # inherited WAYLAND_DISPLAY, socket, bus, PipeWire graph or microphone.
        require(Path(recorder).is_absolute(), "expected absolute wf-recorder path")
        video = work / f"capture-{protected}.mkv"
        rec = start("wf-" + str(protected), recorder, "-D", "--no-dmabuf", "-c", "ffv1",
                    "-g", "0,0 380x600", "-r", "12", "-f", video)
        time.sleep(1)
        require(rec.poll() is None, "direct Wayland recorder failed")
        rec.send_signal(signal.SIGINT)
        require(rec.wait(timeout=4) == 0, "direct Wayland recorder exit")
        frames = run("ffmpeg", "-v", "error", "-i", video, "-f", "rawvideo", "-pix_fmt", "rgb24", "-")
        stride = 380 * 600 * 3
        require(len(frames) >= 3 * stride and len(frames) % stride == 0, "short recording")
        count = 0
        for offset in range(0, len(frames), stride):
            im = Image.frombytes("RGB", (380, 600), frames[offset:offset+stride])
            if box(im, pink) or box(im, green):
                count += 1
        require((count == 0) == protected, "unexpected pixels in direct recording")
        print(f"Direct recording with Focus={protected}: {count}/{len(frames)//stride} frames with thumbnails")

    def idle():
        until(lambda: workers() == 0, "capture workers stopped", seconds=2)
        time.sleep(.2)
        im = screen()
        require(not any(box(im, c) for c in (blue, pink, green)), "stale window pixels")

    def client(title, color, app="studio"):
        child = start(title, "python3", "-I", "-c", CLIENT, app, title, color)
        until(lambda: any(w["title"] == title and w["app_id"] == app for w in windows()), title)
        return child

    def leave_workspace(index):
        time.sleep(.3)
        run("umbriel", "msg", "workspace-switch", "--index", str(index))
        until(lambda: not any(w["visible"] for w in windows()), "blank workspace")
        time.sleep(.5)

    def private_lock(label):
        # The pointer socket has already verified the UID and private server
        # PID. Do not open a second connection or consult a host display.
        read = cc["blur"]["read_wl_event"]
        reg = pointer._sync_id
        pointer._sync_id += 4
        pointer._wire(1, 1, pointer._args(reg))
        pointer._wire(1, 0, pointer._args(reg+1))
        manager = None
        while True:
            obj, opcode, data = read(pointer.sock)
            if obj == reg + 1:
                break
            if obj == reg and opcode == 0 and data[8:].startswith(b"ext_session_lock_manager_v1\0"):
                manager = data[:-4] + pointer._args(1, reg+2)
        require(manager is not None, "lock protocol missing")
        pointer._wire(reg, 0, manager)
        pointer._wire(reg+2, 1, pointer._args(reg+3))
        # Umbriel activates its secure blank after 3s when no lock surface is provided.
        pointer.sock.settimeout(7)
        while True:
            obj, opcode, data = read(pointer.sock)
            if obj == reg + 3:
                require(opcode == 0, "private lock denied")
                break
        try:
            until(lambda: workers() == 0, label + " while compositor locked", seconds=2)
            time.sleep(.25)
            require(not workers(), "capture restarted while locked")
            print(label, "private ext-session-lock without login1 signal OK")
        finally:
            pointer.sock.settimeout(3)
            pointer._wire(reg+3, 2)
            pointer._wire(reg+2, 0)
            pointer.roundtrip()

    if os.environ.get("RUSTI_CHECK_OVERVIEW") == "1":
        def overview():
            return json.loads(ctl("status", "--json"))["overview_open"]

        def press(held):
            pointer._wire(5, 2, pointer._args(pointer._now(), 272, held))
            pointer._wire(5, 4)
            pointer.roundtrip()

        bar = mapped("rusti-bar")[0]
        require(bar["w"] == bar["exclusive_zone"] == 36, "Ink bar geometry changed")
        x, h = bar["x"], pointer.height
        move(800, 200)
        until(permitted, "preview policy ready")
        # A transparent wrapper can still blur the pixels outside a rounded panel.
        bg = cc["blur"]["CheckerboardBackground"](work / "runtime", env["WAYLAND_DISPLAY"],
                                                   compositor.pid, pointer.width, h)
        try:
            ctl("toggle", "bar")
            until(lambda: not mapped("rusti-bar"), "hidden bar")
            time.sleep(.45)
            base = screen()
            ctl("toggle", "bar")
            until(lambda: mapped("rusti-bar"), "restored bar")
            time.sleep(.45)
            diff = ImageChops.difference(screen(), base)
            require(diff.getbbox() == (x, 6, x+36, h-6), f"Ink paint bounds {diff.getbbox()}")
            for left in (x, x+33):
                for top in (6, h-10):
                    require(not diff.crop((left, top, left+3, top+4)).getbbox(), "blur outside corner")
            snapshot("Ink-Rundung", f"0,{h-100} 100x100")
        finally:
            bg.close()
        print("Ink blur confined to the rounded 36 px panel with both 6 px gaps clear")

        client("Forest", "#128373")
        client("Lake", "#395ac7")
        leave_workspace(2)
        client("Rose", "#a93975")
        run("umbriel", "msg", "workspace-switch", "--index", "1")
        until(lambda: any(w["title"] == "Lake" and w["focused"] and w["visible"]
                          for w in windows()), "other window focused")
        ids = {w["title"]: w["id"] for w in windows()}
        time.sleep(.45)
        # The 720p fixture has three workspace numbers followed by the overview icon.
        pointer.click(x+18, 203)
        until(overview, "overview button")
        move(1100, 100)
        until(lambda: displayed(green, blue, pink), "source and destination previews")
        time.sleep(.5)
        require(not workers(), "overview started extra Rusti capture streams")
        region = f"0,0 {pointer.width}x{h}"
        snapshot("Workspace-Overview", region)
        (work / "twins").touch()
        until(lambda: all(w["title"] == "Twin" for w in windows()), "identical titles")
        im = screen()
        def center(color):
            left, top, right, bottom = box(im, color)
            return (left + right) // 2, (top + bottom) // 2

        sx, sy = center(green)
        dx, dy = center(pink)
        move(sx, sy)
        time.sleep(.12)
        press(1)
        try:
            for i in range(1, 21):
                move(sx+(dx-sx)*i//20, sy+(dy-sy)*i//20)
                time.sleep(.025)
        finally:
            press(0)
        expected = {ids["Forest"]: "ws-2", ids["Lake"]: "ws-1", ids["Rose"]: "ws-2"}
        until(lambda: {w["id"]: w["workspace"] for w in windows()} == expected,
              "only the dragged window moved to workspace 2")
        (work / "twins").unlink()
        until(lambda: {w["title"] for w in windows()} == set(ids), "restore window titles")
        time.sleep(.5)
        snapshot("Workspace-Drop", region)
        with cc["keyboard"](work, keyboard_env, compositor, run) as key:
            key(1)
            until(lambda: not overview(), "Escape closes overview")
            ctl("toggle", "launcher")
            until(lambda: mapped("rusti-launcher"), "launcher open")
            time.sleep(.25)
            for code in (24, 47, 18, 19, 47, 23, 18, 17):  # overview
                key(code)
            key(28)
            until(lambda: overview() and not mapped("rusti-launcher"), "launcher action")
        ctl("focus", "on")
        until(lambda: not overview(), "Focus closes Rusti overview")
        ctl("toggle", "overview", success=False)
        ctl("focus", "off")
        until(permitted, "Focus off")
        require(not overview(), "unexpected reopen after Focus")
        ctl("toggle", "overview")
        until(overview, "CLI open")
        sharing(True)
        until(lambda: not overview(), "screen sharing closes overview")
        ctl("toggle", "overview", success=False)
        sharing(False)
        until(permitted, "share ended")
        require(not overview(), "unexpected reopen after share")
        ctl("toggle", "overview")
        until(overview, "CLI reopen")
        ctl("toggle", "overview")
        until(lambda: not overview(), "CLI close")
        ctl("toggle", "overview")
        until(overview, "overview before simulated lock")
        (work / "locked").touch()
        until(lambda: not permitted() and not overview(), "login1 lock closes overview")
        ctl("toggle", "overview", success=False)
        (work / "locked").unlink()
        until(permitted, "unlock")
        config = work / "config/rusti/config.toml"
        config.write_text(config.read_text().replace("live_previews = true", "live_previews = false"))
        ctl("reload")
        until(lambda: not permitted(), "disabled previews")
        ctl("toggle", "overview", success=False)
        # Native shortcuts remain independent from Rusti's preview policy.
        run("umbriel", "msg", "overview-open")
        until(overview, "native open")
        time.sleep(.4)
        require(overview(), "closed a native overview")
        run("umbriel", "msg", "overview-close")
        until(lambda: not overview(), "native close")
        print("Bar, drag with identical titles, Escape, launcher, Focus, sharing, CLI, lock and native controls OK")
        return

    if os.environ.get("RUSTI_CHECK_4K") == "1":
        probe = Path(__file__).resolve().parents[1] / "target/release/examples/preview-load"
        require(probe.is_file(), "build preview-load example first")
        for i in range(7):
            client(f"Art{i}", "#395ac7")
        run("umbriel", "output-create", "Large", "3840x2160@60")
        until(lambda: len(mapped("rusti-bar")) == 2, "second virtual output")
        if not any(o["name"] == "Large" and o["focused"] for o in json.loads(run("umbriel", "outputs", "--json"))):
            run("umbriel", "msg", "output-focus-next")
        client("Wide", "#128373")
        run("umbriel", "msg", "window-toggle-fullscreen")
        until(lambda: any(w["title"] == "Wide" and (w["w"], w["h"]) == (3840, 2160)
                          for w in windows()), "4K window")
        time.sleep(.6)
        ids = [w["id"] for w in sorted(windows(), key=lambda w: w["title"] != "Wide")]
        load = start("probe", probe, *ids)
        until(lambda: (work / "large.ready").is_file() or load.poll() is not None, "4K still frame", seconds=10)
        require(load.poll() is None, "probe stopped")
        require(permitted(), "daemon unresponsive")
        run("umbriel", "msg", "window-toggle-fullscreen")
        require(load.wait(timeout=9) == 0, "resize failed")
        print((work / "probe.log").read_text().strip())
        print("Static 4K, resize, 8 simultaneous sources, ninth refused, descriptors released OK")
        return

    # Reuse the private PipeWire graph, session and monitor for optional cards.
    def extensions():
        config = work / "config/rusti/config.toml"
        before = config.read_text()
        catalog = config.with_name("extensions.toml")
        tasks = work / "state/rusti/desk-tasks.json"
        tasks.parent.mkdir(mode=0o700, exist_ok=True)
        layer = "rusti-desktop-widgets"

        def visible():
            return mapped(layer)

        def absent():
            return not mapped(layer)

        def set_tasks(rows):
            tmp = tasks.with_suffix(".new")
            tmp.write_text(json.dumps(rows))
            tmp.chmod(0o600)
            tmp.replace(tasks)

        def pixels():
            return run("grim", "-g", f"{pointer.width-295},0 295x405", "-")

        until(permitted, "privacy before extensions")
        require(absent(), "desktop not empty by default")
        definition = '[build]\nversion=1\nsource="push"\ntitle="Build progress"\n'
        catalog.write_text(definition)
        ctl("reload")
        ctl("widget", "set", "build", '{"percent":60}', success=False)
        require(absent(), "install enabled extension")
        set_tasks(["Private title"])
        config.write_text(before + "\n[bar_extensions]\ntasks=true\n[desktop_widgets]\ntasks=true\nbuild=true\n")
        ctl("reload")
        item, = until(visible, "task count only")
        require(item["layer"] == "bottom" and item["exclusive_zone"] == 0
                and item["keyboard_interactivity"] == "none" and not item["focused"],
                "widget layer can take focus or reserve space")
        time.sleep(.25)
        first = pixels()
        set_tasks([{"title": "Another title", "context": "/example"}])
        time.sleep(.4)
        require(first == pixels(), "task names changed desktop pixels")
        set_tasks(["A", {"title": "B"}])
        until(lambda: pixels() != first, "atomic task count update")
        tasks.chmod(0o644)
        until(absent, "unsafe task data hidden")
        tasks.chmod(0o600)
        until(visible, "private task data restored")
        # A hidden reader must resume with current data, even when Desk
        # replaced the file while both placements were hidden.
        ctl("focus", "on")
        until(absent, "task count hidden")
        set_tasks(["Changed in Focus"])
        require(absent(), "task change bypassed Focus")
        ctl("focus", "off")
        until(lambda: visible() and pixels() == first, "fresh task count after Focus")
        ctl("widget", "set", "build", '{"text":"Rusti","percent":74}')
        def two():
            return len(visible()) == 1 and visible()[0]["h"] > item["h"]
        until(two, "single stack, two cards")
        for value in (0, 1, 100):
            ctl("widget", "set", "build", json.dumps({"percent": value}))
            time.sleep(.1)
            require(two(), "progress endpoints must remain visible")
        require("(progress) reported min width -" not in (work / "rustid.log").read_text(),
                "invalid progress bar dimensions")
        ctl("focus", "on")
        until(absent, "Focus hides stack")
        ctl("widget", "set", "build", '{"text":"updated while private"}')
        require(absent(), "push bypassed Focus")
        ctl("focus", "off")
        until(two, "Focus ended")
        sharing(True)
        until(absent, "share hides cards")
        sharing(False)
        until(two, "unshare")
        for flag in ("inactive", "locked"):
            (work / flag).touch()
            until(absent, "cards hidden when " + flag)
            (work / flag).unlink()
            until(two, "cards restored")
        with (work / "test-pipewire.json").open("a") as out:
            print("[broken\n]", file=out)
        until(absent, "unknown graph hides cards")
        (work / "test-pipewire.json").write_text("[]\n")
        until(two, "graph restored")
        catalog.write_text(definition + 'command=["false"]\n')
        until(lambda: visible() and visible()[0]["h"] == item["h"], "invalid catalog entry only")
        ctl("widget", "set", "build", '{"text":"rejected"}', success=False)
        catalog.write_text(definition)
        ctl("reload")
        require(visible()[0]["h"] == item["h"], "stale push replayed")
        ctl("widget", "set", "build", '{"percent":88}')
        until(two, "catalog recovery")
        ctl("widget", "set", "build", '{"visible":false}')
        until(lambda: visible() and visible()[0]["h"] == item["h"], "hidden push")
        config.write_text(before)
        ctl("reload")
        until(absent, "no layer after disabling desktop")
        ctl("widget", "set", "build", '{"text":"inactive"}', success=False)
        tasks.unlink()
        catalog.unlink()
        print("Widgets: opt-in, Desk count, privacy, live catalog, recovery and teardown OK")

    extensions()
    bar = mapped("rusti-bar")[0]
    require(bar["w"] == bar["exclusive_zone"] == 36, "bar widened")
    x, y = bar["x"] + 18, pointer.height // 2
    move(800, 200)
    client("Aurora", "#395ac7")
    leave_workspace(2)
    idle()
    move(x, y)
    until(lambda: displayed(blue), "first frame on a hidden workspace")
    require(workers() == 1, "expected one source")
    if os.environ.get("RUSTI_CHECK_LOCK") == "1":
        private_lock("Hover")
        move(900, 100)
        time.sleep(.4)
        with cc["keyboard"](work, keyboard_env, compositor, run):
            ctl("toggle", "launcher", "--mode", "windows")
            until(lambda: displayed(blue), "active switcher before lock")
            private_lock("Alt+Tab")
            if json.loads(ctl("status", "--json"))["launcher_mode"]:
                ctl("toggle", "launcher", "--mode", "windows")
            until(lambda: not mapped("rusti-launcher"), "switcher closed")
            idle()
        client("Azure", "#128373")
        leave_workspace(3)
        move(x, y)
        until(lambda: displayed(blue, green), "two windows before lock")
        pointer.click(x, y)
        until(lambda: displayed(blue, green) and box(screen(), blue)[2] < 210, "picker before lock")
        private_lock("Picker")
        return
    for flag in ("locked", "inactive"):
        (work / flag).touch()
        until(lambda: not permitted(), flag)
        idle()
        move(900, 100)
        time.sleep(.25)
        move(x, y)
        time.sleep(.9)
        idle()
        move(900, 100)
        (work / flag).unlink()
        until(permitted, "session unlocked")
        time.sleep(.35)
        move(x, y)
        until(lambda: displayed(blue), "resume after " + flag)
    sharing(True)
    with (work / "test-pipewire.json").open("a") as out:
        print("[broken\n]", file=out)
    time.sleep(.25)
    run("notify-send", "-t", "1000", "Private while the sharing source is unavailable")
    time.sleep(.25)
    status = json.loads(ctl("status", "--json"))
    require(status["desktop"]["calendar_private"] and status["dnd_active"]
            and not status["notification_toasts"] and not mapped("rusti-notification"),
            "sharing protection lost before a valid graph")
    idle()
    move(900, 100)
    time.sleep(.2)
    move(x, y)
    time.sleep(.9)
    idle()
    move(900, 100)
    (work / "test-pipewire.json").write_text("[]\n")
    until(permitted, "fresh PipeWire graph")
    move(x, y)
    until(lambda: displayed(blue), "resume after PipeWire graph loss")
    print("Session locked, inactive, unknown PipeWire state and recovery OK")
    (work / "Aurora.color").write_text("#a93975")
    until(lambda: displayed(pink) and not displayed(blue), "live change without moving pointer")
    move(900, 100)
    idle()
    print("Stationary hover, live content on hidden workspace and cancellation OK")

    second = client("Lagoon", "#128373")
    leave_workspace(3)
    move(x, y)
    until(lambda: displayed(pink, green), "same app, two independent window IDs")
    snapshot("Dock", f"0,{y-45} 368x215")
    require(workers() == 2, "hover workers")
    if recorder:
        direct_recording(False)
    ctl("focus", "on")
    idle()
    move(900, 100)
    move(x, y)
    time.sleep(.85)
    idle()
    if recorder:
        direct_recording(True)
    ctl("focus", "off")
    move(900, 100)
    time.sleep(.25)
    move(x, y)
    until(lambda: displayed(pink, green), "hover after focus")
    pointer.click(x, y)
    until(lambda: displayed(pink, green) and box(screen(), pink)[2] < 210, "picker")
    time.sleep(.35)
    require(workers() == 2, "picker leaked hover workers")
    snapshot("Fensterauswahl", f"0,{y-159} 338x318")
    left, top, right, bottom = box(screen(), pink)
    pointer.click((left + right) // 2, (top + bottom) // 2)
    until(lambda: any(w["title"] == "Aurora" and w["focused"] for w in windows()), "clicked window ID")
    until(lambda: workers() == 0, "closed picker")
    move(900, 100)
    leave_workspace(3)
    print("Focus privacy on open and new hover, multi-window picker and exact click OK")

    with cc["keyboard"](work, keyboard_env, compositor, run) as key:
        ctl("toggle", "launcher", "--mode", "windows")
        until(lambda: mapped("rusti-launcher") and (displayed(green) or displayed(pink)), "window switcher")
        time.sleep(.35)
        snapshot("Fensterwechsel", f"{pointer.width//2-410},{pointer.height//2-255} 820x510")
        before = green if displayed(green) else pink
        after = green if before == pink else pink
        key(108)
        until(lambda: displayed(after) and not displayed(before), "arrow selection")
        require(workers() == 1, "only one switcher preview")
        # Hold back Wayland replies while a new frame is due. Only pause our
        # own private compositor, whose PID was verified by keyboard().
        time.sleep(.35)
        target = work / ("Aurora.color" if after == pink else "Lagoon.color")
        compositor.send_signal(signal.SIGSTOP)
        try:
            target.write_text("#395ac7")
            time.sleep(.18)
            sharing(True)
            until(lambda: not permitted() and not workers(), "revoke before delayed frame")
        finally:
            compositor.send_signal(signal.SIGCONT)
        for _ in range(5):
            require(not displayed(blue), "late frame escaped after sharing started")
        idle()
        target.write_text("#a93975" if after == pink else "#128373")
        print("Pending source dropped before delayed Wayland update OK")
        key(108)
        time.sleep(.4)
        idle()
        key(1)
        until(lambda: not mapped("rusti-launcher"), "close switcher")
        idle()
    move(x, y)
    time.sleep(.95)
    idle()
    move(900, 100)
    sharing(False)
    time.sleep(.4)
    print("Window switcher, arrow keys, Escape and simulated PipeWire share OK")

    if stress:
        red = (207, 32, 46)
        (work / "Aurora.color").write_text("#cf202e")
        (work / "Lagoon.color").write_text("#395ac7")
        (work / "twins").touch()
        until(lambda: [w["title"] for w in windows()] == ["Twin", "Twin"], "identical titles")
        move(x, y)
        until(lambda: displayed(red, blue), "twins with unique colors")
        move(900, 100)
        idle()

        def twin_switch():
            ctl("toggle", "launcher", "--mode", "windows")

        def pair():
            im = screen()
            return bool(box(im, red)), bool(box(im, blue))

        with cc["keyboard"](work, keyboard_env, compositor, run) as key:
            twin_switch()
            until(lambda: sum(pair()) == 1, "initial twin")
            expected = pair()
            for step in range(100):
                expected = expected[::-1]
                key(108)
                def correct():
                    actual = pair()
                    require(not any(actual) or actual == expected, f"wrong pixels at {step}: {actual}, {expected}")
                    return actual == expected
                until(correct, "current twin", seconds=2, poll=.01)
            # Close blue while selected. Never leave blue pixels in a red row.
            if expected[0]:
                key(108)
                until(lambda: pair() == (False, True), "blue twin selected")
            second.terminate()
            second.wait(timeout=3)
            until(lambda: len(windows()) == 1 and not pair()[1], "blue twin removed")
            time.sleep(.25)
            require(not pair()[1], "late pixels from closed twin")
            key(1)
            until(lambda: not mapped("rusti-launcher") and not workers(), "twin switcher closed")
        (work / "twins").unlink()
        (work / "Aurora.color").write_text("#a93975")
        until(lambda: windows()[0]["title"] == "Aurora", "title restored")
        second = client("Lagoon", "#128373")
        (work / "Lagoon.color").write_text("#128373")
        leave_workspace(4)
        print("100 same-title selections, two colors and closing the selected window OK")

    move(x, y)
    until(lambda: displayed(green, pink), "hover before close")
    second.terminate()
    second.wait(timeout=3)
    until(lambda: not displayed(green), "closed window")
    move(900, 100)
    idle()
    move(x, y)
    until(lambda: displayed(pink), "remaining window")
    config = work / "config/rusti/config.toml"
    initial = config.read_text()
    config.write_text(initial.replace("live_previews = true", "live_previews = false"))
    ctl("reload")
    idle()
    move(900, 100)
    time.sleep(.45)
    move(x, y)
    time.sleep(1)
    idle()
    # Reload while still on the icon. Re-enter without additional motion.
    config.write_text(initial)
    ctl("reload")
    move(900, 100)
    time.sleep(.45)
    move(x, y)
    until(lambda: displayed(pink), "preview enabled again")
    print("Window closed, stale pixels removed and preview setting reloaded OK")

    profiles = work / "state/rusti/desk-profiles.json"
    profiles.write_text("invalid")
    profiles.chmod(0o600)
    ctl("reload-profiles", success=False)
    until(lambda: not permitted() and not displayed(pink) and not workers(), "invalid profiles revoke preview")
    profiles.write_text("[]")
    ctl("reload-profiles")
    until(permitted, "profiles repaired")
    profiles.unlink()
    move(900, 100)
    time.sleep(.45)
    move(x, y)
    until(lambda: displayed(pink), "preview restored after profile repair")

    private = work / "private.toml"
    private.write_text((work / "dev-umbriel.toml").read_text().replace("^private-app$", "^studio$"))
    run("umbriel", "config-replace", str(private))
    idle()
    move(900, 100)
    time.sleep(.45)
    move(x, y)
    time.sleep(1)
    idle()
    print("Umbriel block_capture revokes an open preview and prevents new previews OK")
    move(900, 100)
    run("umbriel", "config-replace", str(work / "dev-umbriel.toml"))
    time.sleep(.5)
    colors = [pink, green, blue, (164, 120, 43), (136, 41, 186), (40, 154, 198), (189, 50, 25)]
    for i, color in enumerate(colors[1:]):
        client(f"Canvas{i}", "#%02x%02x%02x" % color)
    leave_workspace(5 if stress else 4)
    move(x, y)
    until(lambda: workers() == 3, "hover limited to three windows")
    time.sleep(.3)
    require(workers() == 3, "hover limit exceeded")
    pointer.click(x, y)

    def shown():
        im = screen()
        return {c for c in colors if box(im, c)}

    until(lambda: 3 <= len(shown()) <= 5, "visible rows")
    time.sleep(.6)
    initial_rows = shown()
    require(3 <= len(initial_rows) <= workers() <= 5, "offscreen previews running")
    move(115, y)
    for _ in range(10):
        pointer._wire(5, 5, pointer._args(0))
        pointer._wire(5, 7, pointer._args(pointer._now(), 0, 15 * 256, 1))
        pointer._wire(5, 4)
        pointer.roundtrip()
        time.sleep(.06)
    time.sleep(.5)
    require(shown() - initial_rows and initial_rows - shown(), "thumbnails did not scroll")
    require(3 <= len(shown()) <= workers() <= 5, "offscreen rows after scrolling")
    pointer.click(900, 100)
    idle()
    require(not shown(), "pixels left after dismissal")
    print("Seven windows, bounded hover, viewport tracking and cleanup OK")
    if stress:
        proc = Path("/proc") / str(daemon.pid)

        def sample():
            status = json.loads(ctl("status", "--json"))
            require(not status["last_error"] and not workers(), "ongoing preview or daemon error")
            return len(list((proc / "fd").iterdir())), status["rss_kib"]

        samples = []
        # Keep a keyboard attached. With no input seat, the compositor
        # deliberately cannot focus the switcher or authorize its preview.
        with cc["keyboard"](work, keyboard_env, compositor, run):
            for iteration in range(211):
                twin_switch()
                until(lambda: workers() == 1, f"preview started, cycle {iteration}", poll=.01)
                until(shown, "painted", seconds=2, poll=.01)
                twin_switch()
                until(lambda: workers() == 0 and not mapped("rusti-launcher"), "released", poll=.015)
                if iteration >= 10 and (iteration - 10) % 50 == 0:
                    time.sleep(.4)
                    samples.append(sample())
                    print("Reopen", iteration - 10, "FDs and RSS KiB", samples[-1])
        require(samples[-1][0] <= samples[0][0] + 1, "file descriptors leaked")
        require(samples[-1][1] <= samples[0][1] + 12288, "unexpected RSS increase")
        require(mapped("rusti-bar")[0]["w"] == 36, "bar lost")
        print("200 full cycles after warm-up OK")
    move(x, y)
    until(shown, "preview before loss of login1")
    (work / "login.stop").touch()
    until(lambda: not permitted(), "login1 disconnected")
    until(lambda: workers() == 0 and not shown(), "login1 failure hid windows")
    move(900, 100)
    (work / "login.stop").unlink()
    start("login-again", "python3", "-I", "-c", LOGIN)
    until(permitted, "login1 recovered")

    # Use the same recorder stand-in as check-capture. Never start the host GPU recorder.
    fixture = runpy.run_path(str(Path(__file__).with_name("check-capture.py")))
    fake = work / "bin/gpu-screen-recorder"
    fake.write_text("#!/usr/bin/python3 -I\nimport json, os, sys, time\nfrom pathlib import Path\n"
                    f"work = Path({str(work)!r})\n" + fixture["FAKES"][fake.name])
    fake.chmod(0o700)
    require(run("sh", "-c", "command -v gpu-screen-recorder").decode().strip() == str(fake),
            "recording fixture not isolated")
    (work / "recorder.mode").write_text("normal")
    move(x, y)
    until(shown, "preview before recording")
    ctl("capture", "record-screen")
    require(not permitted(), "still enabled at Rusti recording start")
    until(lambda: (work / "recorder.pid").exists(), "private recorder")
    until(lambda: not workers() and not shown(), "previews cleared on Rusti recording")
    ctl("capture", "record-stop")
    require(not permitted(), "re-enabled before saving recording")
    until(permitted, "re-enabled after recorder exit")
    print("Loss of login1, recovery, Rusti recording start and finalization with stand-in OK")
    require(not json.loads(ctl("status", "--json"))["last_error"], "daemon error")
    log = (work / "rustid.log").read_text()
    require(not any(m in log for m in ("CRITICAL", "panicked at", "Gtk-WARNING", "Protocol error")), log[-900:])
    print("Diagnostics:", [line for line in log.splitlines() if "WARNING" in line][:3])
