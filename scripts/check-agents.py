#!/usr/bin/env python3
"""Exercise the coding agent list on a private headless desktop.

A fake herdr-core replays JSON lines from a file that this script appends to. If a real
herdr-core is installed, a second pass runs it with private directories inside bwrap.
Set RUSTI_CHECK_SHOTS=DIR to keep screenshots, RUSTI_CHECK_QUICK=1 to skip the CPU sample.
"""
from contextlib import ExitStack
import io
import json
import os
from pathlib import Path
import re
import runpy
import shutil
import signal
import subprocess as sp
import tempfile
import time

from PIL import Image

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/release"
cc = runpy.run_path(str(ROOT / "scripts/check-control-center.py"))
require, until, stop, peer, keyboard, mask = (
    cc[key] for key in ("require", "until", "stop", "peer", "keyboard", "mask"))
SIZE = (1920, 1080)
STATES = {"warning": (235, 13, 107), "critical": (13, 235, 107), "new": (13, 107, 235),
          "working": (235, 107, 13), "stale": (107, 13, 235)}
SHOW = (17, 201, 213)
# Must never leave the parser: terminal titles, messages, commands and full paths.
SECRETS = [b"PRIVATE_TITLE", b"PRIVATE_MESSAGE", b"PRIVATE_COMMAND", b"PRIVATE_FOLDER"]
ESC, ENTER, DOWN = 1, 28, 108
SHOTS = os.environ.get("RUSTI_CHECK_SHOTS")


def terminal(address, state, age_s=0, app="claude", where="", turn=1, seen=0, parent=None, kind=None):
    status = state and {"app": app, "state": state, "msg": "PRIVATE_MESSAGE", "title": "PRIVATE_TITLE"}
    if kind:
        status["kind"] = kind
    return {"address": address, "state": "live", "argv": ["agent", "PRIVATE_COMMAND"], "name": None,
            "cwd": "/srv/PRIVATE_FOLDER", "title": "PRIVATE_TITLE", "status": status, "parent": parent,
            "status_ms": int((time.time() - age_s) * 1000), "turn": turn, "screen": "exact",
            "labels": {"herdr.seen": str(seen), "where": where}, "cols": 80, "rows": 24}


def cpu_ticks(pid):
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return int(fields[11]) + int(fields[12])


def check(work, cleanup):
    require(re.fullmatch(r"[/a-zA-Z0-9._-]+", str(work)) and len(str(work)) < 75, "unsafe or long TMPDIR")
    for name in ("bin", "home", "rt", "data", "shared", "cache", "state", "config/rusti", "light"):
        (work / name).mkdir(mode=0o700, parents=True)
    rt, cfg = work / "rt", work / "config/rusti"
    for name in ("icons", "glib-2.0", "mime"):
        (work / "shared" / name).symlink_to(Path("/usr/share") / name)
    (cfg / "theme.toml").write_bytes((ROOT / "config/theme.toml").read_bytes())
    plain = (ROOT / "config/style.css").read_text()
    marked = plain + "".join(
        f"\n.rusti-bar button.agents-btn.state-{name} {{ background: rgb{rgb}; opacity: 1; transition: none; }}"
        for name, rgb in STATES.items())
    marked += f"\n.notification-card button.notification-action {{ background: rgb{SHOW}; }}\n"
    (cfg / "style.css").write_text(plain)

    events, focus_log = work / "events", work / "focus.log"
    fake, app = work / "bin/herdr-core", work / "bin/herdr-app"
    fake.write_text(f'#!/bin/sh\n[ "$*" = "events --json" ] || exit 2\n'
                    f'exec /usr/bin/tail -n +1 -f {events}\n')
    app.write_text(f'''#!/usr/bin/python3 -I
import json, os, sys, time
if os.path.exists("{work}/app-hangs"):
    time.sleep(60)
if os.path.exists("{work}/app-down"):
    sys.exit("PRIVATE_MESSAGE")
with open("{focus_log}", "a") as log:
    print(json.dumps(sys.argv[1:]), file=log)
''')
    pactl = work / "bin/pactl"
    pactl.write_text("#!/bin/sh\nexit 1\n")
    for tool in (fake, app, pactl):
        tool.chmod(0o700)

    def config(command=None, notify=False, extra=""):
        table = "" if command is None else f'''
[agents]
command = {json.dumps([str(arg) for arg in command])}
focus = ["{app}", "do", "agent.focus", "--terminal"]
window = "herdr-app"
notify = {json.dumps(notify)}
{extra}'''
        (cfg / "config.toml").write_text(
            '[bar]\nwidth = 36\nstart = ["clock", "workspaces", "agents"]\ncenter = []\n' + table)

    def snapshot(*rows):
        # Replace the file, not its contents: a running tail keeps the old one.
        events.unlink(missing_ok=True)
        events.write_text(json.dumps({"channel": None, "seq": 0, "terminals": rows}) + "\n")

    def event(kind, address, data):
        params = {"type": kind, "terminal": address, "seq": 1, "data": data}
        with events.open("a") as out:
            out.write(json.dumps({"jsonrpc": "2.0", "method": "event", "params": params}) + "\n")

    def status(address, state, turn=None, **fields):
        event("status", address, {"status": {"app": "claude", "state": state, "msg": "PRIVATE_MESSAGE", **fields},
                                  "records": {}, "reported": True, "status_ms": int(time.time() * 1000)})
        if turn:
            event("turn", address, {"state": state, "turn": turn})

    live = [f"{command}" for command in (fake, "events", "--json")]
    first = [terminal("t1", "working", 300, where="web shop / 2"), terminal("t2", "idle", 7200, where="notes"),
             terminal("t3", "done", 900, app="codex", where="api / tests", turn=4, seen=3),
             terminal("t4", "error", 30, where="deploy"),
             terminal("t5", "blocked", 200, where="docs / 1", kind="permission"),
             terminal("t6", "working", 10, where="search index"), terminal("t7", None, where="plain shell"),
             terminal("t8", "working", 5, parent="t1"), terminal("t9", "working", 5, parent="t8"),
             terminal("t10", "blocked", 100, parent="t1", where="web shop / 2", kind="question")]
    order = ["t10", "t5", "t4", "t3", "t6", "t1", "t2"]
    snapshot(*first)
    config(live)

    node = cc["blur"]["find_non_nvidia_render_node"]()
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
        result = sp.run(args, env=env, cwd=work, stdin=sp.DEVNULL, capture_output=True, timeout=8)
        require(result.returncode == 0, f"{Path(args[0]).name} failed ({result.returncode}): {result.stderr[-300:]!r}")
        return result.stdout

    def ctl(*args):
        return run(BIN / "rustictl", *args)

    def sandbox(*command):
        return ["/usr/bin/bwrap", "--unshare-all", "--as-pid-1", "--die-with-parent",
                "--ro-bind", "/usr", "/usr", "--ro-bind", "/etc/fonts", "/etc/fonts",
                "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib", "/lib64", "--symlink", "usr/bin", "/bin",
                "--dev", "/dev", "--proc", "/proc", "--bind", work, work,
                "--ro-bind", BIN / "rustid", "/rustid", *command]

    (work / "bus.conf").write_text(f'''<busconfig><type>session</type><listen>{bus}</listen>
<auth>EXTERNAL</auth><policy context="default"><allow send_destination="*"/>
<allow receive_sender="*"/><allow own="*"/></policy></busconfig>''')
    dbus = start("bus.log", "/usr/bin/dbus-daemon", "--nofork", "--config-file=bus.conf")
    until((rt / "bus").is_socket, "private bus")
    peer(rt / "bus", dbus)
    start("logind.log", "/usr/bin/python3", "-I", "-c", cc["LOGIND"])
    until((work / "login-ready").is_file, "private login manager")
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
    peer(ipc, compositor)
    peer(rt / display, compositor)
    env.update(UMBRIEL_SOCKET=str(ipc), WAYLAND_DISPLAY=display)

    def umbriel(what):
        return json.loads(run("/usr/bin/umbriel", what, "--json"))

    # Two windows, so that focusing the configured one is observable.
    for app_id in ("herdr-app", "other-app"):
        start(f"{app_id}.log", "/usr/bin/python3", "-I", "-c", f"""
import gi
gi.require_version('Gtk', '4.0')
from gi.repository import GLib, Gtk
GLib.set_prgname({app_id!r})
Gtk.Window(title='fixture').present()
GLib.MainLoop().run()
""")
        until(lambda: any(w["app_id"] == app_id for w in umbriel("windows")), f"{app_id} window")

    daemon = start("rustid.log", *sandbox("/rustid"))
    until((rt / "ctl").is_socket, "sandboxed rustid")
    pid = peer(rt / "ctl", daemon, sandbox=True)
    pointer = cc["blur"]["VirtualPointer"](rt, display, compositor.pid, *SIZE)
    cleanup.callback(pointer.close)

    def report():
        raw = ctl("status", "--json")
        require(not any(secret in raw for secret in SECRETS + [b"web shop"]), "private text in status")
        return json.loads(raw)

    def counts():
        return report().get("agents")

    def capture():
        return Image.open(io.BytesIO(run("/usr/bin/grim", "-t", "ppm", "-o", "HEADLESS-1", "-")))

    def shot(name, box=None):
        if SHOTS:
            Path(SHOTS).mkdir(parents=True, exist_ok=True)
            time.sleep(0.4)
            if box is None:
                panel = opened()
                require(panel, "launcher missing from screenshot")
                x, y, w, h = (panel[k] for k in "xywh")
                box = (max(0, x - 8), max(0, y - 8), min(SIZE[0], x + w + 8), min(SIZE[1], y + h + 8))
            capture().crop(box).save(Path(SHOTS) / f"agents-{name}.png")

    def layer(namespace):
        return next((l for l in umbriel("layers") if l["mapped"] and l["namespace"] == namespace), None)

    def badge():
        bar = layer("rusti-bar")
        require(bar and bar["w"] == bar["exclusive_zone"] == 36, "bar width changed")
        rail = capture().crop((0, 0, 36, SIZE[1]))
        for name, rgb in STATES.items():
            hits = mask(rail, rgb)
            if hits.histogram()[255] > 100:
                return name, hits.getbbox()
        return None, None

    def shows(name):
        until(lambda: badge()[0] == name, f"bar state {name}")

    def children(path=events):
        # Only processes that belong to this private directory.
        found = []
        for proc in Path("/proc").glob("[0-9]*"):
            try:
                line = (proc / "cmdline").read_bytes()
            except OSError:
                continue
            if str(path).encode() in line.split(b"\0"):
                found.append(int(proc.name))
        return found

    def focused():
        return [json.loads(line) for line in focus_log.read_text().splitlines()] if focus_log.exists() else []

    def opened():
        return layer("rusti-launcher")

    def launch():
        ctl("toggle", "launcher", "--mode", "agents")
        until(opened, "agent list")
        time.sleep(0.25)

    def expect_focus(address, action):
        before = len(focused())
        action()
        until(lambda: len(focused()) > before, f"focus call for {address}")
        require(focused()[before:] == [["do", "agent.focus", "--terminal", address]],
                f"wrong focus call, expected {address}: {focused()[before:]}")

    def reload(*args, **kwargs):
        config(*args, **kwargs)
        ctl("reload")

    until(lambda: layer("rusti-bar"), "bar")
    until(lambda: counts() == dict(blocked=2, error=1, finished=1, working=2, idle=1), "agent counts")
    require(len(children()) == 1, "expected exactly one child")

    # Unmodified theme first, for the screenshots.
    shot("bar", (0, 0, 220, 260))
    pointer._wire(5, 1, pointer._args(pointer._now(), 18, 191, *SIZE))
    pointer._wire(5, 4)
    time.sleep(0.9)
    shot("tooltip", (0, 0, 480, 340))
    launch()
    require(report()["launcher_mode"] == "agents", "launcher mode")
    shot("launcher")
    ctl("toggle", "launcher", "--mode", "agents")
    until(lambda: not opened(), "launcher closed")
    (cfg / "style.css").write_text(marked)
    ctl("reload")

    with keyboard(work, env, compositor, run) as key:
        # 1. Order: walk down the list and let Enter report each address.
        shows("warning")
        for steps, address in enumerate(order):
            launch()
            for _ in range(steps):
                key(DOWN)
            expect_focus(address, lambda: key(ENTER))
            until(lambda: not opened(), "launcher closes after Enter")
        until(lambda: any(w["app_id"] == "herdr-app" and w["focused"] for w in umbriel("windows")),
              "configured window focused")
        print("Launcher: order, Enter argument and window focus: OK")

        # 2. The module opens the same list, and typing filters it.
        left, top, right, bottom = badge()[1]
        pointer.click((left + right) // 2, (top + bottom) // 2)
        until(opened, "launcher from the bar")
        time.sleep(0.25)
        for code in (25, 24):  # "po" matches only "deploy" as a subsequence of the name
            key(code)
        for code in (14, 14, 32, 18, 25):  # erase, then "dep"
            key(code)
        expect_focus("t4", lambda: key(ENTER))
        until(lambda: not opened(), "launcher closes")

        # 3. Live update: the selection follows the address, not the position.
        launch()
        for _ in range(4):
            key(DOWN)  # t6
        status("t2", "blocked", kind="auth")
        until(lambda: counts()["blocked"] == 3, "live update")
        time.sleep(0.3)
        shot("live-update")
        expect_focus("t6", lambda: key(ENTER))
        until(lambda: not opened(), "launcher closes")
        print("Launcher: bar click, filter and live selection: OK")

        # 4. Failures stay visible in the open launcher.
        for flag, name in (("app-down", "focus-failed"), ("app-hangs", "focus-timeout")):
            (work / flag).touch()
            calls = len(focused())
            launch()
            key(ENTER)
            time.sleep(0.5 if flag == "app-down" else 5.6)
            require(opened() and len(focused()) == calls, "failed focus closed the launcher")
            shot(name)
            key(ESC)
            until(lambda: not opened(), "launcher closes")
            (work / flag).unlink()
        require(not children(app), "focus command outlived its deadline")
        print("Launcher: unavailable and hanging Herdr: OK")

        # 5. Bar priority: blocked, error, finished, working, idle, hidden.
        for address in ("t2", "t5", "t10"):
            status(address, "working")
        shows("critical")
        status("t4", "working")
        shows("new")
        event("labels", "t3", {"labels": {"herdr.seen": "4", "where": "api / tests"}})
        shows("working")
        for address in ("t1", "t2", "t4", "t5", "t6", "t8", "t9", "t10"):
            event("finished", address, {"exit_code": 0})
        shows("stale")
        require(counts() == dict(blocked=0, error=0, finished=0, working=0, idle=1), "remaining idle agent")
        event("removed", "t3", {})
        shows(None)
        launch()
        shot("empty")
        key(ESC)
        until(lambda: not opened(), "launcher closes")
        # A subscriber that fell behind gets a fresh snapshot.
        with events.open("a") as out:
            out.write(json.dumps({"jsonrpc": "2.0", "method": "missed",
                                  "params": {"seq": 9, "terminals": [terminal("t20", "working", where="late")]}}) + "\n")
        shows("working")
        print("Bar: every state, missed snapshot, hidden when empty, 36 px: OK")

        # 6. The source comes back after it dies.
        old = children()
        os.kill(old[0], signal.SIGKILL)
        until(lambda: children() and children() != old and badge()[0] == "working", "source restart", 8)
        print("Source: restarted after a crash: OK")

        # 7. Notifications.
        ctl("notification", "clear")
        snapshot(terminal("t1", "blocked", kind="permission"), terminal("t2", "working"), terminal("t3", "working"))
        reload(live, notify=True)
        shows("warning")
        (cfg / "style.css").write_text(plain)
        ctl("reload")
        time.sleep(1.6)
        require(report()["notification_count"] == 0, "initial snapshot was announced")
        status("t2", "blocked", turn=2, kind="question")
        until(lambda: report()["notification_toasts"] == 1, "toast for a blocked agent")
        until(lambda: layer("rusti-notification"), "toast surface")
        shot("toast", (640, 0, 1280, 200))
        (cfg / "style.css").write_text(marked)
        ctl("reload")
        box = until(lambda: mask(capture(), SHOW).getbbox(), "Show button", 3)
        expect_focus("t2", lambda: pointer.click((box[0] + box[2]) // 2, (box[1] + box[3]) // 2))
        until(lambda: report()["notification_count"] == 0, "toast closes after Show")
        # Finished and seen within the delay: nothing. Finished and unseen: once.
        status("t3", "done", turn=2)
        event("labels", "t3", {"labels": {"herdr.seen": "2"}})
        time.sleep(1.6)
        require(report()["notification_count"] == 0, "announced a turn that was seen")
        status("t3", "working")
        status("t3", "done", turn=3)
        until(lambda: report()["notification_toasts"] == 1, "toast for an unseen turn")
        for _ in range(3):
            event("title", "t3", {"title": "PRIVATE_TITLE"})
        time.sleep(1.4)
        require(report()["notification_count"] == 1, "announced one turn twice")
        expect_focus("t3", lambda: ctl("notification", "invoke-latest"))
        ctl("toggle", "dnd")
        until(lambda: report()["dnd_active"], "DND")
        status("t3", "working")
        time.sleep(0.3)
        status("t3", "blocked", turn=4)
        until(lambda: report()["notification_unread"] == 1, "history entry in DND")
        require(report()["notification_toasts"] == 0 and not layer("rusti-notification"), "toast in DND")
        ctl("toggle", "dnd")
        ctl("notification", "clear")
        # Only t4 changed while the source was away. Its old neighbors stay quiet.
        snapshot(terminal("t1", "blocked", kind="permission"), terminal("t2", "blocked", turn=2),
                 terminal("t3", "blocked", turn=4), terminal("t4", "blocked"), terminal("t5", "working"),
                 *(terminal(f"t{n}", "done", 900, parent="t5") for n in (6, 7, 8)))
        old = children()
        os.kill(old[0], signal.SIGKILL)
        until(lambda: report()["notification_count"] == 1, "alert after a reconnect", 8)
        time.sleep(1.4)
        require(report()["notification_count"] == 1, "a reconnect repeated old alerts")
        expect_focus("t4", lambda: ctl("notification", "invoke-latest"))
        event("finished", "t5", {"exit_code": 0})
        until(lambda: counts()["finished"] == 3, "helpers without their parent")
        time.sleep(1.6)
        require(report()["notification_count"] == 0, "announced helpers that finished long ago")
        print("Notifications: baseline, blocked, seen, unseen, Show, once per turn, DND, reconnect, helpers: OK")

        # 8. Spinner titles must not cost anything noticeable.
        if os.environ.get("RUSTI_CHECK_QUICK") != "1":
            begin, ticks, sent = time.monotonic(), cpu_ticks(pid), 0
            while (elapsed := time.monotonic() - begin) < 60:
                event("title", f"t{1 + sent % 3}", {"title": f"PRIVATE_TITLE {sent}"})
                sent += 1
                time.sleep(max(0, sent / 20 - elapsed))
            cpu = 100 * (cpu_ticks(pid) - ticks) / os.sysconf("SC_CLK_TCK") / (time.monotonic() - begin)
            print(f"CPU: {sent} title events in 60 s, rustid {cpu:.3f} %")
            require(sent >= 1150 and cpu < 0.5, "title churn is too expensive")

        # 9. Off means off.
        require(children(), "source missing before removal")
        reload()
        until(lambda: not children(), "child reaped after removal")
        shows(None)
        require(counts() is None, "counts without a source")
        launch()
        shot("disabled")
        key(ENTER)
        key(ESC)
        until(lambda: not opened(), "launcher closes")
        missing = work / "no-such-socket"
        reload(live, extra=f'socket = "{missing}"')
        time.sleep(1.5)
        require(not children(), "started the command without its socket")
        missing.touch()
        until(children, "source starts once the socket exists", 8)
        reload()
        until(lambda: not children(), "child reaped again")
        print("Source: reaped on reload, waits for its socket: OK")

    real = Path(os.environ.get("RUSTI_HERDR_CORE", Path.home() / ".local/bin/herdr-core"))
    if real.is_file():
        real_core(work, real, start, run, sandbox, reload, shows, counts, children, until)
    else:
        print("SKIP: no real herdr-core")

    snapshot(terminal("t1", "working"))
    reload(live)
    until(children, "source before quit")
    ctl("quit")
    require(daemon.wait(timeout=5) == 0 and not (rt / "ctl").exists(), "unclean rustid shutdown")
    until(lambda: not children(), "child reaped on quit")
    log = (work / "rustid.log").read_bytes()
    require(not any(secret in log for secret in SECRETS + [b"web shop"]), "private text in log")
    require(not re.search(rb"Gtk-WARNING|Gtk-CRITICAL|Gdk-|GLib-|panicked at", log), "GTK or runtime diagnostic")
    print("PASS: agents on a private desktop")


def real_core(work, binary, start, run, sandbox, reload, shows, counts, children, until):
    """The same source against the installed program, with nothing but private directories."""
    core = work / "bin/hc-real"
    shutil.copyfile(binary, core)
    core.chmod(0o700)
    reports = work / "reports"
    os.mkfifo(reports, 0o600)
    agent = work / "bin/agent"
    agent.write_text(f"""#!/bin/sh
printf '\\033]0;PRIVATE_TITLE\\007'
exec 3<>{reports}
while read -r line <&3; do printf '\\033]7501;%s\\033\\\\' "$line"; done
""")
    agent.chmod(0o700)
    # The core runs inside this sandbox and ends with it. No host bus, home or /run.
    start("core.log", *sandbox(core, "events", "--json"))
    sock = work / "rt/herdr-core/default.sock"
    until(sock.is_socket, "private herdr-core", 10)
    row = json.loads(run(*sandbox(core, "run", "--bg", "--json", "--label", "where=real / 1", agent)))
    reload([core, "events", "--json"], extra=f'socket = "{sock}"')

    def say(text):
        with reports.open("w") as out:
            out.write(text + "\n")

    def only(**expected):
        until(lambda: counts() == dict(dict(blocked=0, error=0, finished=0, working=0, idle=0), **expected),
              f"real core: {expected}")

    until(lambda: counts() is not None, "real source")
    only()
    say("app=claude:state=working")
    only(working=1)
    say("app=claude:state=blocked:kind=permission")
    only(blocked=1)
    shows("warning")
    say("app=claude:state=working")
    say("app=claude:state=done")
    only(finished=1)
    run(*sandbox(core, "label", row["address"], "herdr.seen=9"))
    only(idle=1)
    run(*sandbox(core, "kill", row["address"]))
    only()
    shows(None)
    reload()
    print("Real herdr-core: working, blocked, finished, seen, killed: OK")


def interrupted(*_):
    raise SystemExit("interrupted")


if __name__ == "__main__":
    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupted)
    with tempfile.TemporaryDirectory(prefix="ag-", dir=os.environ.get("TMPDIR")) as tmp, ExitStack() as cleanup:
        try:
            check(Path(tmp).resolve(), cleanup)
        except Exception:
            log = Path(tmp) / "rustid.log"
            print(log.read_text(errors="replace")[-1500:] if log.exists() else "no rustid log")
            raise
