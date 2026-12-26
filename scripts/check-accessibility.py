"""Private test module for check-geometry-motion.py --accessibility."""
import json
from pathlib import Path
import runpy
import time

import dbus
import gi
gi.require_version("Atspi", "2.0")
from gi.repository import Atspi

ROOT = Path(__file__).resolve().parents[1]
REGISTRY = "org.a11y.atspi.Registry"
ACCESS = "org.a11y.atspi.Accessible"


# One synthetic sink with read-back. No access to the host sound server.
OUTPUT_FIXTURE = """
  set-sink-volume) echo "$3" > "$HOME/volume" ;;
  --format=json) if [ "$3" = sinks ]; then
      pct=50%
      if [ -f "$HOME/volume" ]; then read -r pct < "$HOME/volume"; fi
      echo '[{"name":"stub","description":"Test","mute":false,"volume":{"mono":{"value_percent":"'"$pct"'"}}}]'
    else
      echo '[]'
    fi ;;
"""


def prepare(work, env, start, until):
    # No host session, host desktop or global accessibility setting.
    private = work / "runtime" / "a11y"
    address = f"unix:path={private}"
    (work / "a11y.conf").write_text((work / "bus.conf").read_text().replace(
        env["DBUS_SESSION_BUS_ADDRESS"], address))
    start("access-bus", "dbus-daemon", "--nofork", f"--config-file={work / 'a11y.conf'}")
    until(private.is_socket, "private accessibility bus")
    env.pop("NO_AT_BRIDGE")
    env.update(GTK_A11Y="atspi", AT_SPI_BUS_ADDRESS=address)
    start("registry", "/usr/lib/at-spi2-registryd")
    bus = dbus.bus.BusConnection(address)
    until(lambda: bus.name_has_owner(REGISTRY), "private registry")
    bus.close()


def check(work, run, start, ctl, mapped, daemon, until, require, env, compositor, focus_cycles=0):
    cc = runpy.run_path(str(ROOT / "scripts/check-control-center.py"))
    private = work / "runtime"
    require(env["AT_SPI_BUS_ADDRESS"] == f"unix:path={private}/a11y", "accessibility isolation")
    bus = dbus.bus.BusConnection(env["AT_SPI_BUS_ADDRESS"])
    keyboard_env = dict(env, WAYLAND_DISPLAY=str(private / env["WAYLAND_DISPLAY"]))

    def tree(service=REGISTRY, path="/org/a11y/atspi/accessible/root"):
        obj = bus.get_object(service, path, introspect=False)
        node = dbus.Interface(obj, ACCESS)
        name = str(obj.Get(ACCESS, "Name", dbus_interface="org.freedesktop.DBus.Properties", timeout=2))
        states = int(node.GetState(timeout=2)[0])
        role = str(node.GetRoleName(timeout=2))
        yield name, role, states
        for child in node.GetChildren(timeout=2):
            yield from tree(*child)

    def read():
        try:
            return list(tree())
        except dbus.DBusException:
            # A row or layer can disappear during the tree walk.
            return []

    def names(rows, state):
        return [name for name, _, mask in rows if mask & (1 << int(state))]

    def expect(prefix, *, selected=None, pressed=None, labels=()):
        observed = []

        def match():
            nonlocal observed
            rows = read()
            observed = names(rows, Atspi.StateType.FOCUSED)
            if len(observed) != 1 or not observed[0].startswith(prefix):
                return False
            if selected and names(rows, Atspi.StateType.SELECTED) != [selected]:
                return False
            if pressed and pressed not in names(rows, Atspi.StateType.PRESSED):
                return False
            if set(labels) - {name for name, _, _ in rows}:
                return False
            missing = [role for name, role, _ in rows if not name.strip()
                       and (role.endswith("button") or role in {"switch", "slider", "text box"})]
            require(not missing, f"unlabelled controls at {prefix}: {missing}")
            return observed[0]

        try:
            return until(match, f"keyboard focus at {prefix}", seconds=3, poll=.12)
        except RuntimeError:
            print("Last focus in the synthetic session:", observed)
            raise

    def returned():
        windows = json.loads(run("umbriel", "windows", "--json"))
        return (any(w.get("active") and w["title"] == "KeyboardTest" for w in windows)
                and all(layer["keyboard_interactivity"] == "none" for layer in mapped("rusti-bar"))
                and not mapped("rusti-popup-backdrop"))

    def check_power_keys(key):
        # The daemon and login1 double must share this scenario's private bus.
        bus_addr = f"unix:path={private / 'bus'}"
        require(env["DBUS_SYSTEM_BUS_ADDRESS"] == env["DBUS_SESSION_BUS_ADDRESS"] == bus_addr,
                "power test requires a private login manager")
        environ = Path(f"/proc/{daemon.pid}/environ").read_bytes().split(b"\0")
        require(f"DBUS_SYSTEM_BUS_ADDRESS={bus_addr}".encode() in environ, "unexpected system bus")
        requests = work / "power.requests"

        def sent():
            return requests.read_text().splitlines() if requests.exists() else []

        confirmed = []
        for label, method, code in [("Restart", "Reboot", 28), ("Power Off", "PowerOff", 28),
                                    ("Restart", "Reboot", 96), ("Power Off", "PowerOff", 57)]:
            ctl("toggle", "control-center")
            expect("Focus")
            key(25, alt=True)
            expect("Back to controls")
            for _ in range(28):
                key(15, shift=True)
                if expect("") == label:
                    break
            expect(label)
            key(code, hold=1.6)
            time.sleep(.25)
            require(sent() == confirmed, "one held key confirmed " + label)
            expect("Activate " + label + " again to confirm")
            # A separate, deliberate activation must still work.
            time.sleep(.6)
            key(code)
            confirmed.append(method)
            until(lambda: sent() == confirmed and returned(), "one mock " + method)
        print("Session: held Enter and Space require a separate confirmation OK")

    def check_lock(key):
        def report():
            return json.loads(ctl("status", "--json"))

        until(lambda: not report()["dnd_active"], "unlocked session")
        ctl("toggle", "control-center")
        expect("Focus")
        key(64)
        expect("Calendar ·")
        run("notify-send", "-t", "0", "Visible fixture")
        until(lambda: mapped("rusti-notification"), "unlocked toast")
        expect("Calendar ·")
        (work / "locked").touch()
        until(lambda: returned() and report()["dnd_active"] and not mapped("rusti-notification"),
              "lock clears the toast and returns bar keyboard input")
        run("notify-send", "-t", "0", "Hidden fixture")
        until(lambda: report()["notification_count"] == 2, "private history updated")
        rows = read()
        require(rows and not any("fixture" in name.lower() for name, _, _ in rows)
                and not report()["notification_toasts"], "locked text in accessibility tree")
        (work / "locked").unlink()
        until(lambda: not report()["dnd_active"], "unlock")
        require(not mapped("rusti-notification") and not report()["notification_toasts"],
                "private notifications replayed after unlock")
        print("Lock: input returned, banners and accessible text cleared, no replay OK")

    def check_hotplug(key):
        # The output commands must address only the disposable compositor.
        ipc = Path(env["UMBRIEL_SOCKET"])
        require(ipc.parent == private and env["WLR_BACKENDS"] == "headless", "unsafe output fixture")
        cc["peer"](ipc, compositor)
        typed = work / "typed"
        before = typed.read_bytes()

        def bars():
            return {b["output"]: b for b in mapped("rusti-bar")}

        def bar_focus(output):
            ctl("toggle", "control-center")
            expect("Focus")
            key(64)  # F6
            expect("Calendar ·")
            until(lambda: bars().get(output, {}).get("focused"), "bar focus on " + output)

        def received(extra):
            until(lambda: typed.read_bytes() == before + extra, "input after output change")

        original, = bars()
        require(original.startswith("HEADLESS-"), "unexpected initial output")
        bar_focus(original)
        run("umbriel", "output-create", "Assist", "1280x800@60")
        until(lambda: set(bars()) == {original, "Assist"}, "second bar")
        key(1)
        until(returned, "focus return with two outputs")

        bar_focus(original)
        run("umbriel", "msg", "output-disable", original)
        until(lambda: [(b["output"], b["keyboard_interactivity"]) for b in mapped("rusti-bar")] == [("Assist", "none")],
              "no keyboard grab after removing the focused output")
        # Umbriel migrates the terminal to a new, inactive workspace. Select
        # the occupied workspace using the same keyboard path as a user.
        bar_focus("Assist")
        for _ in range(4):
            key(108)  # Down
            if " · 1 window" in expect(""):
                break
        require(" · 1 window" in expect("Workspace "), "missing relocated terminal")
        key(28)
        until(returned, "select relocated workspace")
        key(45)
        received(b"x")
        run("umbriel", "msg", "output-enable", original)
        until(lambda: set(bars()) == {original, "Assist"}, "reconnected bar")
        run("umbriel", "output-destroy", "Assist")
        until(lambda: set(bars()) == {original} and returned(), "client after reconnect")
        key(45)
        received(b"xx")
        print("Hotplug: keyboard recovery on the remaining output and after reconnect OK")

    def stress(key):
        typed = work / "typed"
        count = 0
        for i in range(focus_cycles):
            for surface in ("launcher", "control-center", "bar"):
                if surface == "launcher":
                    ctl("toggle", "launcher", "--mode", "apps")
                    until(lambda: any(l["focused"] for l in mapped("rusti-launcher")), "launcher focus")
                else:
                    ctl("toggle", "control-center")
                    until(lambda: any(l["focused"] for l in mapped("rusti-popup")), "panel focus")
                    if surface == "bar":
                        key(64)
                        until(lambda: any(l["focused"] for l in mapped("rusti-bar")), "bar focus")
                if i % 10 == 0:
                    run("notify-send", "-t", "700", "Background item")
                    until(lambda: mapped("rusti-notification"), "notification during input")
                key(1)
                until(returned, f"keyboard return {surface} {i}")
                key(45)  # x
                count += 1
                until(lambda: typed.read_bytes() == b"x" * count, f"input after {surface} {i}")
            if (i + 1) % 10 == 0:
                print(f"Focus: {i+1} cycles, {count} keys returned to the previous client")
        require(typed.read_bytes() == b"x" * count, "stray input or lost keystroke")

    def check_keys(key):
        # Linux input codes. The virtual keyboard checks the compositor peer PID.
        esc, tab, enter, f6, f10, home, up, left, end, down = 1, 15, 28, 64, 68, 102, 103, 105, 107, 108
        # A compositor's active flag alone is insufficient. Verify the bytes
        # received by the previous client, including any accidental Escapes.
        start("term", "foot", "-T", "KeyboardTest", "python3", "-I", "-c", """
import os, tty
tty.setraw(0)
with open("typed", "wb", buffering=0) as out:
    while data := os.read(0, 256):
        out.write(data)
""")
        until((work / "typed").exists, "private text receiver")
        until(returned, "fixture client")
        ctl("toggle", "control-center")
        expect("Focus", labels=["Screen brightness, percent", "Output volume, percent", "Quiet mode"])
        key(tab)
        expect("Customize quick controls")
        key(tab, shift=True)
        expect("Focus")
        key(f10, shift=True)
        expect("Back to controls", labels=["15 minutes", "Until turned off"])
        key(left, alt=True)
        expect("Focus")
        key(31, alt=True)  # S
        expect("Back to controls", labels=["Color profile · Ink", "Decrease Bar width", "Animations"])
        key(left, alt=True)
        expect("Rusti Settings")
        for code, name in [(18, "Customize quick controls"), (25, "Session and devices"),
                           (30, "Audio devices")]:
            key(code, alt=True)
            expect("Back to controls")
            key(left, alt=True)
            expect(name)
        for _ in range(12):
            key(tab)
            if expect("") == "Quiet mode":
                break
        expect("Quiet mode")
        key(57)
        expect("Quiet mode", pressed="Quiet mode")
        key(57)
        until(lambda: not json.loads(ctl("status", "--json"))["dnd_active"], "leave quiet mode")
        for _ in range(12):
            key(tab)
            if expect("") == "Output volume, percent":
                break
        expect("Output volume, percent")
        volume = work / "home/volume"
        for code, percent in ((106, "51%"), (105, "50%")):
            key(code)
            until(lambda: volume.exists() and volume.read_text().strip() == percent, "volume " + percent)
            expect("Output volume, percent")
        key(25, alt=True)
        expect("Back to controls")
        for _ in range(10):
            key(tab)
            if expect("") == "Notifications":
                break
        expect("Notifications")
        # A replacement must not leave the old Dismiss button armed.
        session = dbus.bus.BusConnection(env["DBUS_SESSION_BUS_ADDRESS"])
        service = "org.freedesktop.Notifications"
        try:
            owner = session.call_blocking("org.freedesktop.DBus", "/org/freedesktop/DBus",
                                          "org.freedesktop.DBus", "GetConnectionUnixProcessID",
                                          "s", (service,), timeout=2)
            require(owner == daemon.pid, "private notification owner")
            notifications = dbus.Interface(session.get_object(service, "/org/freedesktop/Notifications"), service)

            def notify(text, replace=0):
                return notifications.Notify("Demo", replace, "", text, "", [], {}, 0, timeout=2)

            note = notify("First")
            key(enter)
            expect("Back to controls", labels=["Dismiss · Demo · First"])
            for _ in range(7):
                key(tab)
                if expect("").startswith("Dismiss · Demo"):
                    break
            expect("Dismiss · Demo")
            notify("Second", note)
            expect("Unread", labels=["Dismiss · Demo · Second"])
            key(enter)
            time.sleep(.25)
            require(json.loads(ctl("status", "--json"))["notification_count"] == 1,
                    "Enter dismissed the replacement")
            notifications.CloseNotification(note)
            key(left, alt=True)
            expect("Focus")
        finally:
            session.close()
        print("Controls: named buttons, sliders, duration, details and notification replacement OK")

        key(f6)
        expect("Calendar ·")
        key(down)
        expect("Workspace 1 ·")
        key(end)
        last = expect("Volume ·")
        key(tab)
        expect("Calendar ·")
        key(tab, shift=True)
        expect(last)
        key(home)
        expect("Calendar ·")
        key(enter)
        expect("Today", labels=["Reminder title", "Add reminder"])
        key(esc)
        until(returned, "calendar releases input")
        print("Bar: bidirectional wrap, workspace name, Home/End and calendar OK")

        ctl("toggle", "control-center")
        expect("Focus")
        key(f6, shift=True)
        expect(last)
        key(f6)
        expect("Focus")
        key(f6)
        expect("Calendar ·")
        # Choose a pinned entry with no launch command in this fixture.
        for _ in range(12):
            key(down)
            focused = expect("")
            if "desktop entry missing" in focused:
                break
        require("desktop entry missing" in focused, "fixture dock entry missing")
        key(f10, shift=True)
        item = expect("", labels=["Unpin from dock"])
        key(tab, shift=True)
        expect("Unpin from dock")
        key(tab)
        expect(item)
        key(down)
        until(lambda: names(read(), Atspi.StateType.FOCUSED) not in ([], [item]), "next dock action")
        key(esc)
        expect(focused)
        key(esc)
        until(returned, "dock and bar release input")
        ctl("toggle", "bar")
        until(lambda: not mapped("rusti-bar"), "hidden bar")
        ctl("toggle", "control-center")
        expect("Focus")
        key(f6)
        time.sleep(.25)
        expect("Focus")
        key(esc)
        until(returned, "hidden bar does not capture input")
        ctl("toggle", "bar")
        until(lambda: mapped("rusti-bar"), "bar shown")
        print("Bar: reverse entry, F6 return, dock menu, hidden bar and Escape OK")
        check_power_keys(key)

        ctl("toggle", "launcher", "--mode", "apps")
        search = "Search all sources"
        expect(search, selected="Notes", pressed="All sources")
        for keycode, alt, result in [(down, False, "Terminal"), (up, False, "Notes"),
                                     (end, True, "Terminal"), (home, True, "Notes")]:
            key(keycode, alt=alt)
            expect(search, selected=result)
        key(tab)
        expect("Search Windows", selected="KeyboardTest", pressed="Windows")
        key(tab, shift=True)
        expect(search, pressed="All sources")
        key(esc)
        until(returned, "launcher releases input")
        print("Launcher: focused search, selected result, source and boundary navigation OK")

        desk = start("desk", "python3", "-I", ROOT / "scripts/rusti-desk", "--tasks")
        expect("Tasks", pressed="Tasks", labels=["Today", "Recovery", "Versions", "Add a task"])
        key(f6)
        expect("Refresh")
        key(tab)
        expect("Add a task")
        key(30)
        key(f6)
        expect("Tasks")
        key(f6, shift=True)
        expect("Add a task")
        key(f6)
        key(down)
        expect("Spaces", pressed="Tasks")
        key(enter)
        expect("Spaces", pressed="Spaces")
        key(esc)
        require(desk.wait(timeout=4) == 0, "Desk exit")
        until(returned, "Desk releases input")
        print("Desk: named sidebar, draft focus, page selection and Escape OK")
        check_lock(key)
        if focus_cycles:
            stress(key)
            check_hotplug(key)

    try:
        with cc["keyboard"](work, keyboard_env, compositor, run) as key:
            check_keys(key)
        require(daemon.poll() is None, "shell exited")
        for name in ("rustid", "desk"):
            log = (work / f"{name}.log").read_text()
            require(not any(s in log for s in ("CRITICAL", "Traceback", "g_value_get_", "panicked")),
                    f"{name} reported a runtime error")
    finally:
        bus.close()
