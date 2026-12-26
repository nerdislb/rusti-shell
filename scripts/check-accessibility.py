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


def check(work, run, start, ctl, mapped, daemon, until, require, env, compositor):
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

    def check_keys(key):
        # Linux input codes. The virtual keyboard checks the compositor peer PID.
        esc, tab, enter, f6, f10, home, up, left, end, down = 1, 15, 28, 64, 68, 102, 103, 105, 107, 108
        start("term", "foot", "-T", "KeyboardTest", "sleep", "100")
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
