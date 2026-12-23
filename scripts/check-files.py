#!/usr/bin/env python3
"""Exercise file search and project workspaces on a private Umbriel output with a private plocate database."""
from contextlib import ExitStack
import io
import json
import os
from pathlib import Path
import re
import runpy
import signal
import subprocess as sp
import tempfile
import time

from PIL import Image

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/release"
SHOTS = ROOT / "target/check-files"
cc = runpy.run_path(str(ROOT / "scripts/check-control-center.py"))
require, until, stop, peer, mask, keyboard, interrupted = (
    cc[key] for key in ("require", "until", "stop", "peer", "mask", "keyboard", "interrupted"))
SIZE = (1280, 800)
CHOSEN = (241, 15, 113)
ENTER, DOWN, ESC = 28, 108, 1
KEYS = {c: (code, False) for start, row in ((2, "1234567890-="), (16, "qwertyuiop"), (30, "asdfghjkl;'"),
                                            (44, "zxcvbnm,./"), (57, " ")) for code, c in enumerate(row, start)}
KEYS |= {c: (KEYS[base][0], True) for c, base in zip('"$()*?', "'4908/")}
KEYS |= {c.upper(): (code, True) for c, (code, _) in list(KEYS.items()) if c.isalpha()}

# Records each call, then becomes the real plocate. "hang" keeps a search running until it is killed,
# "stall" does so after the output.
PLOCATE = """#!/usr/bin/python3 -I
import json, os, subprocess, sys, time
from pathlib import Path
work = Path(__file__).parent.parent
with (work / "plocate.calls").open("a") as log:
    print(json.dumps(sys.argv[1:]), file=log)
if (work / "hang").exists():
    time.sleep(60)
database = ["-d", "/nowhere/plocate.db"] if (work / "no-database").exists() else []
if (work / "stall").exists():
    subprocess.run(["/usr/bin/plocate", *sys.argv[1:]])
    time.sleep(60)
os.execv("/usr/bin/plocate", [__file__, *database, *sys.argv[1:]])
"""
GIO = """#!/usr/bin/python3 -I
import json, sys
from pathlib import Path
with (Path(__file__).parent.parent / "gio.calls").open("a") as log:
    print(json.dumps(sys.argv[1:]), file=log)
"""
# A project application: records its directory and arguments, then maps one window.
APP = """#!/usr/bin/python3 -I
import json, os, sys, time
from pathlib import Path
work = Path(__file__).parent.parent
with (work / "app.calls").open("a") as log:
    print(json.dumps([os.getcwd(), *sys.argv[1:]]), file=log)
while sys.argv[1].startswith("slow") and not (work / "release").exists():
    time.sleep(.05)
os.execv("/usr/bin/foot", ["foot", "--app-id=" + sys.argv[1], "/usr/bin/sleep", "120"])
"""


def fixture(home):
    """Creates the searched tree and returns the expected order for "report"."""
    ranked = ["docs/Report", "new/report.txt", "old/report.txt", "report plans", "report-final.pdf",
              "docs/my-report.odt", "report plans/a.md"]
    noise = [".private/report.txt", "code/.git/report", "code/target/report", "code/__pycache__/report.pyc"]
    noise += [f"code/node_modules/{i:04}/report" for i in range(2500)]
    extra = ["--help me.txt", """it's "$(touch pwned)" *.txt""", "it's another.txt", "alphabet.txt", "alpine.txt"]
    deep = "clients/Example & Partners/2026/planning/third quarter/drafts"
    extra += [f"{deep}/quarterly figures with a very long descriptive file name.xlsx", "music/quarterly.ogg",
              "pictures/quarterly.png", "quarterly.tar.gz", "quarterly.desktop", "films/quarterly.mkv"]
    for i, name in enumerate([*noise, *extra, "gone/report.txt", *reversed(ranked)]):
        path = home / name
        if name == "report plans":
            continue  # created by its content
        path.parent.mkdir(parents=True, exist_ok=True)
        path.touch()
        os.utime(path, (1_700_000_000 + i,) * 2)
    return [str(home / name) for name in ranked]


def check(work, cleanup):
    require(re.fullmatch(r"[/a-zA-Z0-9._-]+", str(work)) and len(str(work)) < 75, "unsafe or long TMPDIR")
    for name in ("bin", "home", "rt", "data", "shared", "cache", "state", "config/rusti"):
        (work / name).mkdir(mode=0o700, parents=True)
    rt, cfg, home = work / "rt", work / "config/rusti", work / "home"
    ranked = fixture(home)
    database = work / "plocate.db"
    sp.run(["/usr/bin/updatedb", "-l", "0", "-o", database, "-U", home, "--prunepaths", "", "--prunenames", "",
            "--prunefs", "", "--prune-bind-mounts", "no"], check=True, timeout=20)
    (home / "gone/report.txt").unlink()

    for name, text in (("plocate", PLOCATE), ("gio", GIO), ("app", APP),
                       ("wl-copy", '#!/bin/sh\nexec /usr/bin/cat > "$HOME/../copied"\n'),
                       ("pactl", "#!/bin/sh\nexit 1\n")):
        (work / "bin" / name).write_text(text)
        (work / "bin" / name).chmod(0o700)
    for name in ("env", "umbriel"):
        (work / "bin" / name).symlink_to(Path("/usr/bin") / name)
    for name in ("icons", "glib-2.0", "mime"):
        (work / "shared" / name).symlink_to(Path("/usr/share") / name)
    project = home / "my 'project' $HOME"
    project.mkdir()
    literal = "$(touch pwned)"

    def projects(name, command, **extra):
        fields = dict(name=name, path=str(project), command=command, **extra)
        return "[[launcher.projects]]\n" + "".join(f"{k} = {json.dumps(v)}\n" for k, v in fields.items())

    base = "[animations]\nenabled = false\n[launcher]\n"
    entries = "".join([projects("Plain", ["app", "plain"]),
                       projects("Demo", ["app", "one", literal], workspace="demo", apps=[["app", "two", "a b"], ["app", "slow"]]),
                       projects("Later", ["app", "slow-start"], workspace="later"),
                       projects("Second", ["app", "slow-second"], workspace="second"),
                       projects("Broken", ["app", "good"], workspace="broken", apps=[["not-installed", "x"]])])
    config = cfg / "config.toml"
    config.write_text(base + entries)
    (cfg / "theme.toml").write_bytes((ROOT / "config/theme.toml").read_bytes())
    style = (ROOT / "config/style.css").read_text()
    marker = f"\n.rusti-launcher button.result.chosen.chosen {{ background: rgb{CHOSEN}; transition: none; }}\n"
    (cfg / "style.css").write_text(style + marker)

    node = cc["blur"]["find_non_nvidia_render_node"]()
    require(node, "no non-NVIDIA render node")
    bus = f"unix:path={rt}/bus"
    env = dict(PATH=str(work / "bin"), HOME=str(home), TMPDIR=str(work), LANG="C.UTF-8", TZ="UTC0",
               XDG_RUNTIME_DIR=str(rt), XDG_DATA_HOME=str(work / "data"), XDG_DATA_DIRS=str(work / "shared"),
               XDG_CONFIG_HOME=str(work / "config"), XDG_CONFIG_DIRS=str(work / "config"),
               XDG_CACHE_HOME=str(work / "cache"), XDG_STATE_HOME=str(work / "state"), RUSTI_CONFIG_DIR=str(cfg),
               RUSTI_CONTROL_SOCKET=str(rt / "ctl"), RUSTI_RENDERER="cairo", GDK_BACKEND="wayland", GTK_A11Y="none",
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

    (work / "bus.conf").write_text(f"""<busconfig><type>session</type><listen>{bus}</listen>
<auth>EXTERNAL</auth><policy context="default"><allow send_destination="*"/>
<allow receive_sender="*"/><allow own="*"/></policy></busconfig>""")
    dbus = start("bus.log", "/usr/bin/dbus-daemon", "--nofork", "--config-file=bus.conf")
    until((rt / "bus").is_socket, "private bus")
    peer(rt / "bus", dbus)
    (work / "umbriel.toml").write_text(f"""[general]
autostart = []
xwayland = false
show_cheatsheet = false
[output.HEADLESS-1]
mode = "{SIZE[0]}x{SIZE[1]}@60"
scale = 1.0
""")
    compositor = start("umbriel.log", "/usr/bin/umbriel", "-c", work / "umbriel.toml")
    ipc = until(lambda: next(rt.glob("umbriel-wayland-*.sock"), None), "private Umbriel")
    display = ipc.stem.removeprefix("umbriel-")
    peer(ipc, compositor)
    peer(rt / display, compositor)
    env.update(UMBRIEL_SOCKET=str(ipc), WAYLAND_DISPLAY=display)
    # No host home, /run, devices or network. The private database sits at the default path.
    daemon = start("rustid.log", "/usr/bin/bwrap", "--unshare-all", "--as-pid-1", "--die-with-parent",
                   "--ro-bind", "/usr", "/usr", "--ro-bind", "/etc/fonts", "/etc/fonts",
                   "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib", "/lib64", "--symlink", "usr/bin", "/bin",
                   "--dev", "/dev", "--proc", "/proc", "--bind", work, work,
                   "--ro-bind", database, "/var/lib/plocate/plocate.db",
                   "--ro-bind", BIN / "rustid", "/rustid", "/rustid")
    until((rt / "ctl").is_socket, "sandboxed rustid")
    peer(rt / "ctl", daemon, sandbox=True)

    def umbriel(kind):
        return json.loads(run("/usr/bin/umbriel", kind, "--json"))

    def calls(name):
        path = work / f"{name}.calls"
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def launcher():
        return next((l for l in umbriel("layers") if l["namespace"] == "rusti-launcher" and l["mapped"]), None)

    def capture():
        image = Image.open(io.BytesIO(run("/usr/bin/grim", "-t", "ppm", "-o", "HEADLESS-1", "-")))
        require(image.size == SIZE, "unexpected capture scale")
        return image

    def chosen():
        """Top edge of the selected result, None while there are no results."""
        box = mask(capture(), CHOSEN).getbbox()
        return box and box[1]

    def running():
        found = []
        for proc in Path("/proc").glob("[0-9]*"):
            try:
                if str(work / "bin/plocate").encode() in (proc / "cmdline").read_bytes():
                    found.append(proc.name)
            except OSError:
                pass
        return found

    def reload():
        run(BIN / "rustictl", "reload")

    def shot(name):
        image = capture()
        layer = launcher()
        SHOTS.mkdir(parents=True, exist_ok=True)
        x, y, w, h = (layer[k] for k in "xywh")
        image.crop((x - 12, y - 12, x + w + 12, y + h + 12)).save(SHOTS / f"{name}.png")

    until(lambda: any(l["namespace"] == "rusti-bar" and l["mapped"] for l in umbriel("layers")), "bar")
    with keyboard(work, env, compositor, run) as key:
        def write(text):
            for char in text:
                code, shift = KEYS[char]
                key(code, shift=shift)

        def show(mode="files"):
            require(not launcher(), "launcher still open")
            run(BIN / "rustictl", "toggle", "launcher", "--mode", mode)
            until(launcher, mode + " launcher")
            time.sleep(.2)

        def closed():
            until(lambda: not launcher(), "launcher dismissal")

        def close():
            key(ESC)
            closed()

        def search(query, position=0):
            show()
            write(query)
            first = until(chosen, "results")
            for _ in range(position):
                before = chosen()
                key(DOWN)
                until(lambda: chosen() not in (None, before), "next result")
            return first

        def copy():
            copied = work / "copied"
            copied.unlink(missing_ok=True)
            key(46, True)
            closed()
            return until(lambda: copied.exists() and copied.read_bytes(), "copied path").decode()

        # Nothing runs before there is something to look for.
        show()
        write("r")
        time.sleep(.4)
        require(not calls("plocate") and not chosen(), "search below two characters")
        close()

        # 2500 noise files sort in between, more than are ever ranked or shown.
        order = []
        for i in range(6):  # the first page
            search("report", i)
            order.append(copy())
        require(order == ranked[:6], f"unexpected order: {[Path(p).name for p in order]}")
        search("report")
        for _ in range(6):
            key(DOWN)
        time.sleep(.2)
        require(copy() == ranked[6], "path match is not last")
        search("report")
        for _ in range(7):
            key(DOWN)
        time.sleep(.2)
        require(copy() == ranked[0], "noise, hidden or vanished entries listed")
        print("Files: ranking, noise, hidden and vanished entries, copy: OK")

        search("REPORT txt")
        key(ENTER)
        closed()
        require(until(lambda: calls("gio"), "gio call") == [["open", ranked[1]]], "wrong file opened")
        search("report", 1)
        key(ENTER, True)
        closed()
        until(lambda: len(calls("gio")) == 2, "folder call")
        require(calls("gio")[1] == ["open", str(Path(ranked[1]).parent)], "wrong folder opened")
        search("report")
        (work / "copied").unlink(missing_ok=True)
        key(30, True)  # select the query
        key(46, True)
        time.sleep(.4)
        require(launcher() and not (work / "copied").exists(), "copied a path over the selected text")
        close()
        print("Files: Enter, Ctrl+Enter and Ctrl+C: OK")

        search("--help")
        require(copy() == str(home / "--help me.txt"), "option-like query")
        special = str(home / """it's "$(touch pwned)" *.txt""")
        search("""it's "$(touch pwned)" *""")
        key(ENTER)
        closed()
        until(lambda: calls("gio")[-1] == ["open", special], "literal file name")
        patterns = [f"{home}*{word}*" for word in ("it's", '"$(touch', 'pwned)"', r"\*")]
        require(calls("plocate")[-1][3:] == patterns, "query was not literal")
        require(not list(work.rglob("pwned")), "query reached a shell")
        print("Files: options, quotes, globs and $() are literal: OK")

        # "home" is only part of the search folder's own path.
        total = len(calls("plocate"))
        show()
        write("home report")
        until(lambda: len(calls("plocate")) > total and not running(), "search for the folder's own name")
        time.sleep(.3)
        require(not chosen(), "the search folder's own path matched")
        close()

        # Every keystroke has to kill the search it replaces.
        before = len(calls("plocate"))
        (work / "hang").touch()
        show()
        write("al")
        until(lambda: len(calls("plocate")) == before + 1, "first search")
        for i, char in enumerate("pha"):
            old = running()
            require(len(old) == 1, f"{len(old)} searches running")
            write(char)
            until(lambda: len(calls("plocate")) == before + 2 + i, "replacement search")
            require(not set(old) & set(running()), "replaced search still running")
        require(not chosen(), "results from a cancelled search")
        (work / "hang").unlink()
        write("bet")
        until(chosen, "final results")
        until(lambda: not running(), "search exit")
        key(DOWN)  # the only match: alpine belongs to a cancelled query
        require(copy() == str(home / "alphabet.txt"), "stale results")
        (work / "hang").touch()
        show()
        write("alp")
        until(running, "search before dismissal")
        close()
        until(lambda: not running(), "search after dismissal", 2)
        show()
        write("alp")
        until(running, "search before source switch")
        key(15)
        until(lambda: not running(), "search after source switch", 2)
        close()
        (work / "hang").unlink()
        print("Files: typing, closing and switching sources leave no plocate behind: OK")

        # Workspaces
        def launch(name):
            show("projects")
            write(name)
            until(chosen, "project")
            time.sleep(.15)
            key(ENTER)

        def placed():
            names = {ws["id"]: ws["name"] for ws in umbriel("workspaces")}
            return {w["app_id"]: names[w["workspace"]] for w in umbriel("windows")}

        def focused():
            return next(ws["name"] for ws in umbriel("workspaces") if ws["focused"])

        launch("plain")
        closed()
        until(lambda: placed() == {"plain": "1"}, "plain project on the current workspace")
        launch("demo")
        closed()
        until(lambda: len(calls("app")) == 4, "all applications")
        require(focused() == "demo", "workspace not focused")
        require(sorted(calls("app")[1:]) == sorted([[str(project), "one", literal], [str(project), "two", "a b"],
                                                    [str(project), "slow"]]), "directory or arguments")
        until(lambda: len(placed()) == 3, "first windows")
        run("/usr/bin/umbriel", "msg", "workspace-focus-last")
        until(lambda: focused() != "demo", "other workspace")
        (work / "release").touch()  # the slow window maps after the user has left
        until(lambda: placed() == {"plain": placed()["plain"], "one": "demo", "two": "demo", "slow": "demo"},
              "all windows on the project workspace")
        launch("demo")
        closed()
        until(lambda: focused() == "demo", "switch to the open project")
        time.sleep(.4)
        require(len(calls("app")) == 4, "open project started again")
        (work / "release").unlink()
        launch("later")
        closed()
        until(lambda: len(calls("app")) == 5, "slow project")
        launch("second")
        closed()
        until(lambda: len(calls("app")) == 6, "second slow project")
        launch("later")  # still opening, although it is not the latest launch
        closed()
        time.sleep(.4)
        require(len(calls("app")) == 6 and focused() == "later", "opening project started again")
        (work / "release").touch()
        until(lambda: placed().get("slow-start") == "later" and placed().get("slow-second") == "second",
              "slow project windows")
        (cfg / "style.css").write_text(style)
        reload()
        show("projects")
        write("broken")
        time.sleep(.2)
        key(ENTER)
        until(lambda: placed().get("good") == "broken", "working part of a broken project")
        time.sleep(.3)
        require(launcher(), "partial failure was hidden")
        shot("project-partial")
        close()
        print("Projects: start on the named workspace, switch only when open, partial failure: OK")

        # Messages and the default look, for the reviewer.
        def message(name, query="report", searches=1):
            total = len(calls("plocate")) + searches
            show()
            write(query)
            until(lambda: len(calls("plocate")) >= total and not running(), name)
            time.sleep(.3)
            shot(name)
            close()

        message("results")
        message("long-names", "quarterly")
        message("no-match", "zzyzx", 2)
        message("too-short", "r", 0)
        (work / "stall").touch()
        started = time.monotonic()
        message("partial")  # ends only when the time limit kills the search
        require(time.monotonic() - started < 6, "time limit")
        (work / "stall").unlink()
        (work / "no-database").touch()
        message("no-database")
        (work / "no-database").unlink()
        (work / "bin/plocate").rename(work / "bin/plocate.off")
        message("no-plocate", searches=0)
        (work / "bin/plocate.off").rename(work / "bin/plocate")
        config.write_text(base + 'file_dirs = ["/usr/share"]\n' + entries)
        reload()
        message("not-indexed", searches=2)

        # Hidden files and folders of the user's choice.
        (cfg / "style.css").write_text(style + marker)
        config.write_text(base + f'file_dirs = ["{home}/.private", "{home}/old"]\nfile_hidden = true\n' + entries)
        reload()
        search("report")
        require(copy() == str(home / "old/report.txt"), "file_dirs order")
        search("report", 1)
        require(copy() == str(home / ".private/report.txt"), "hidden folder")
        print("Files: file_dirs and file_hidden: OK")

    show_status = run(BIN / "rustictl", "status", "--json")
    state = b"".join(p.read_bytes() for p in (work / "state").rglob("*") if p.is_file())
    for source in (show_status, state, (work / "rustid.log").read_bytes(), (work / "umbriel.log").read_bytes()):
        for private in (b"report", b"alphabet", b"zzyzx", b"quarterly", b".private", b"help me"):
            require(private not in source, "file name or query leaked")
    run(BIN / "rustictl", "quit")
    require(daemon.wait(timeout=5) == 0, "unclean rustid shutdown")
    require(not re.search(rb"Gtk-WARNING|Gtk-CRITICAL|Gdk-|GLib-|panicked at", (work / "rustid.log").read_bytes()),
            "GTK or runtime diagnostic")


if __name__ == "__main__":
    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupted)
    with tempfile.TemporaryDirectory(prefix="files-", dir=os.environ.get("TMPDIR")) as tmp, ExitStack() as cleanup:
        check(Path(tmp).resolve(), cleanup)
    print("PASS: file search and project workspaces on a private desktop")
